//! The owner confirms a specific local manifest on every participating hall.
//! Only the coordinator talks to peers. Each node keeps its own rollback worker.
use crate::{cross_api::Cross, gateway::{hall_key, Gateway}, versions};
use onehall_core::{cross::{model::invalid, store}, error::HallError};
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::PathBuf, process::Stdio, sync::{Arc, Mutex}, time::Duration};
use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, sync::mpsc, time::{sleep, timeout}};

type Result<T> = std::result::Result<T, HallError>;
type Versions = BTreeMap<String,String>;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Package {
    version: String,
    #[serde(default)]
    sha256: String,
}

fn root() -> Result<PathBuf> {
    std::env::var_os("ONEHALL_RELEASE_DIR").map(PathBuf::from).filter(|p| p.is_absolute())
        .ok_or_else(|| invalid("本堂尚未配置升级目录"))
}

fn packages(bytes: &[u8], only: &str) -> Result<BTreeMap<String, Package>> {
    let mut map: BTreeMap<String, Package> = serde_json::from_slice(bytes).map_err(|_| invalid("升级清单格式错误"))?;
    for (key, p) in &map {
        let acp = key.ends_with("_acp");
        if !matches!(key.as_str(), "codeg"|"claude_code"|"codex"|"antigravity"|"claude_code_acp"|"codex_acp"|"antigravity_acp")
            || versions::parts(&p.version).is_none()
            || if acp { !p.sha256.is_empty() } else { p.sha256.len()!=64 || !p.sha256.bytes().all(|b| b.is_ascii_hexdigit()) }
        { return Err(invalid("升级组件、版本或摘要无效")); }
    }
    if only != "all" { map.retain(|k,_| k == only); }
    if map.is_empty() { return Err(invalid("清单中没有所选组件")); }
    Ok(map)
}

async fn installed(c: &Cross) -> Versions {
    let v = versions::inventory(c.codeg.as_ref()).await;
    let mut result = Versions::new();
    if let Some(s) = v["codeg"].as_str() { result.insert("codeg".into(), s.into()); }
    for row in v["agents"].as_array().into_iter().flatten() {
        for (field, suffix) in [("cli",""), ("acp","_acp")] {
            if let Some(s) = row[field].as_str() {
                result.insert(format!("{}{suffix}", row["id"].as_str().unwrap()), s.into());
            }
        }
    }
    result
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Plan {
    id: String,
    name: String,
    before: Versions,
    target: Versions,
    digest: String,
}

// A joined branch has a local identity and a different id issued by HQ.
async fn address(c:&Cross, me:&store::Identity) -> Result<String> {
    if let Some(link)=store::load_link(&c.db).await?.filter(|l|l.enabled && me.role=="branch") {
        return Ok(link.hall_id);
    }
    Ok(me.hall_id.clone())
}

async fn load(c: &Cross, only: &str) -> Result<(Plan,Value)> {
    let me = store::identity(&c.db).await?.ok_or_else(|| invalid("本堂尚未登记"))?;
    let dir = root()?;
    let path = dir.join("release.json");
    let meta = tokio::fs::symlink_metadata(&path).await.map_err(|_| invalid("缺少本堂升级清单"))?;
    if !meta.is_file() || meta.len() > 16384 {return Err(invalid("升级清单文件不符合要求"));}
    let bytes = tokio::fs::read(path).await.map_err(|_| invalid("无法读取本堂升级清单"))?;
    let map = packages(&bytes,only)?;
    let current = installed(c).await;
    let mut before = Versions::new();
    let mut target = Versions::new();
    let mut changes = json!({});
    for (key,p) in map {
        let old = current.get(&key).ok_or_else(|| invalid("无法核实已安装版本"))?;
        before.insert(key.clone(),old.clone());
        target.insert(key.clone(),p.version.clone());
        if versions::parts(old) > versions::parts(&p.version) { return Err(invalid("禁止降级，请重新准备清单")); }
        if old == &p.version { continue; }
        let cli = match key.as_str() {
            "codex" => "codex", "claude_code" => "claude", "antigravity" => "agy", _ => "",
        };
        let path = if cli.is_empty() { None } else { versions::executable(cli) };
        changes[&key] = json!({"package":p,"path":path,"old":old});
    }
    let plan = Plan {id:address(c,&me).await?,name:me.name,before,target,digest:format!("{:x}",Sha256::digest(bytes))};
    Ok((plan,json!({"dir":dir,"changes":changes,"hq":me.role=="hq"})))
}

pub async fn plan(c:&Cross, v:&Value) -> Result<Value> {
    if std::env::var_os("ONEHALL_RELEASE_DIR").is_none() { return Ok(Value::Null); }
    Ok(json!(load(c,v["only"].as_str().unwrap_or("all")).await?.0))
}

#[derive(Default)]
struct Node {
    id: String,
    phase: &'static str,
    tx: Option<mpsc::Sender<String>>,
}

#[derive(Clone, Default)]
pub struct Manager {
    job: Arc<Mutex<Value>>,
    local: Arc<Mutex<Node>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start { fleet: bool, only: String, plans: Vec<Plan> }

impl Manager {
    pub fn status(&self) -> Value { self.job.lock().unwrap().clone() }

    pub async fn start(&self, c:Arc<Cross>, body:Value) -> Result<Value> {
        let mut req:Start = serde_json::from_value(body).map_err(|_| invalid("升级请求格式错误"))?;
        let me = store::identity(&c.db).await?.ok_or_else(|| invalid("未登记"))?;
        let mut members = vec![(address(&c,&me).await?,me.name)];
        if req.fleet {
            if me.role!="hq" { return Err(invalid("仅总堂可发起四堂升级")); }
            for p in store::list_peers(&c.db).await?.into_iter().filter(|p|p.enabled) {
                if !c.hub.connected_id(&p.hall_id) { return Err(invalid("有分堂离线")); }
                members.push((p.hall_id,p.name));
            }
            if members.len()!=4 { return Err(invalid("需要三个已启用的分堂")); }
        }
        if req.plans.len()!=members.len() || !req.plans.iter().any(|p|p.before!=p.target) {
            return Err(invalid("升级范围不完整或已是目标版本"));
        }
        let mut nodes = Vec::new();
        for (i,(id,name)) in members.into_iter().enumerate() {
            let pos = req.plans.iter().position(|p|p.id==id && p.name==name).ok_or_else(|| invalid("堂口已变，请刷新"))?;
            let plan = req.plans.remove(pos);
            if nodes.first().is_some_and(|n:&Member|n.plan.target!=plan.target) { return Err(invalid("四堂目标版本不一致")); }
            nodes.push(Member {addr:(i!=0).then(||hall_key(&id)), plan});
        }
        let gateway = c.hub.gateway.get().cloned().ok_or_else(|| invalid("网关尚未就绪"))?;
        let mut job = self.job.lock().unwrap();
        if job["running"]==true {return Err(invalid("已有升级任务"));}
        let id = uuid::Uuid::new_v4().to_string();
        *job=json!({"id":id,"running":true,"steps":[]});
        let manager=self.clone();
        tokio::spawn(async move {
            let outcome=coordinate(&*gateway,&nodes,&id,&req.only,&manager.job).await;
            let mut j=manager.job.lock().unwrap();
            j["result"]=json!(outcome);
            j["running"]=json!(false);
        });
        Ok(job.clone())
    }

    pub fn node(&self, v:&Value) -> Result<Value> {
        let n=self.local.lock().unwrap();
        if n.id.is_empty() || v["id"] != n.id {return Err(invalid("升级编号不匹配"));}
        Ok(json!(n.phase))
    }

    pub fn step(&self, c:Arc<Cross>, updates:&versions::Updates, v:Value) -> Result<Value> {
        let id=v["id"].as_str().filter(|s|uuid::Uuid::parse_str(s).is_ok()).ok_or_else(||invalid("升级编号错误"))?.to_owned();
        let action=v["action"].as_str().unwrap_or_default();
        let mut n=self.local.lock().unwrap();
        if action=="prepare" {
            if n.tx.is_some() || updates.status()["running"]==true || n.phase=="manual" || id==n.id {
                return Err(invalid("升级被占用或需要人工核对"));
            }
            let (tx,rx)=mpsc::channel(2);
            *n=Node{id,phase:"checking",tx:Some(tx)};
            let local=self.local.clone();
            let updates=updates.clone();
            tokio::spawn(async move {
                let phase=run_node(&c,&updates,v,rx,&local).await.unwrap_or("rejected");
                let mut node=local.lock().unwrap();
                node.phase=phase;
                node.tx=None;
            });
        } else {
            if id!=n.id || !matches!((action,n.phase),("apply","ready")|("commit","verified")|("rollback",_)) {
                return Err(invalid("升级阶段不匹配"));
            }
            n.tx.as_ref().ok_or_else(||invalid("升级已结束"))?.try_send(action.into()).map_err(|_|invalid("操作已排队"))?;
            n.phase="pending";
        }
        Ok(json!(true))
    }
}

struct Member {addr:Option<String>, plan:Plan}

#[async_trait::async_trait]
trait Transport: Sync {
    async fn invoke(&self, node:&Member, op:&str, body:Value) -> Option<Value>;
}

#[async_trait::async_trait]
impl Transport for Gateway {
    async fn invoke(&self, node:&Member, op:&str, body:Value) -> Option<Value> {
        let h=vec![("content-type".into(),"application/json".into())];
        let bytes=serde_json::to_vec(&body).ok()?;
        let path=format!("/cross/{op}");
        let r=match &node.addr {
            Some(key)=>self.http_to_branch(key,"hall","POST",&path,h,&bytes).await,
            None=>self.serve_local("POST",&path,&h,bytes).await,
        };
        if r.status!=200 {return None;}
        serde_json::from_slice(&r.body).ok()
    }
}

async fn phase(t:&impl Transport, n:&Member, id:&str, only:&str, action:&str, job:&Mutex<Value>) -> String {
    let body=json!({"id":id,"action":action,"only":only,"plan":n.plan});
    job.lock().unwrap()["current"]=json!({"name":n.plan.name,"action":action});
    let result=timeout(Duration::from_secs(1200),async {
        let sent=t.invoke(n,"release_step",body).await.is_some();
        if !sent && action=="prepare" {return "unknown".into();}
        for _ in 0..1200 {
            match t.invoke(n,"release_node",json!({"id":id})).await {
                Some(v) => {
                    let s=v.as_str().unwrap_or("unknown");
                    if !matches!(s,"pending"|"checking"|"applying") {return s.to_owned();}
                }
                None => return "unknown".into(),
            }
            sleep(Duration::from_secs(1)).await;
        }
        "unknown".into()
    }).await.unwrap_or_else(|_|"unknown".into());
    job.lock().unwrap()["steps"].as_array_mut().unwrap().push(json!({"name":n.plan.name,"action":action,"state":result}));
    result
}

async fn coordinate(t:&impl Transport,nodes:&[Member],id:&str,only:&str,job:&Mutex<Value>) -> &'static str {
    for (action,expected) in [("prepare","ready"),("apply","verified")] {
        for (i,n) in nodes.iter().enumerate() {
            let s=phase(t,n,id,only,action,job).await;
            if s==expected { continue; }
            let mut manual=!matches!(s.as_str(),"busy"|"stale"|"rejected"|"restored");
            let end=if action=="prepare" {i+1} else {nodes.len()};
            for (j,m) in nodes[..end].iter().enumerate().rev() {
                if i==j && matches!(s.as_str(),"busy"|"stale"|"rejected"|"restored"|"manual") {continue;}
                let r=phase(t,m,id,only,"rollback",job).await;
                if !matches!(r.as_str(),"restored"|"rejected") {manual=true;}
            }
            return if manual {"manual"} else {"rolled_back"};
        }
    }
    // Once all nodes have verified, a lost commit acknowledgement is ambiguous.
    // Complete the remaining commits and report uncertainty instead of claiming recovery.
    let mut ok=true;
    for n in nodes { ok &= phase(t,n,id,only,"commit",job).await=="committed"; }
    if ok {"success"} else {"manual"}
}

async fn idle(c:&Cross) -> bool {
    let Some(control)=&c.control else {return false};
    control.idle_for_update().await && control.orphans().await.is_ok_and(|ids|ids.is_empty())
        && c.db.query_one(Statement::from_string(DbBackend::Sqlite,
        "SELECT 1 WHERE EXISTS (SELECT 1 FROM hall_task WHERE status IN ('queued','running','awaiting_permission','cancel_requested')) \
         OR EXISTS (SELECT 1 FROM hall_cross_queue WHERE status IN ('queued','running')) \
         OR EXISTS (SELECT 1 FROM hall_xfer WHERE status='active' AND datetime(updated_at) >= datetime('now', '-1 minute'))"))
        .await.is_ok_and(|row|row.is_none())
}

async fn matches_versions(c:&Cross,want:&Versions) -> bool {
    let found=installed(c).await;
    want.iter().all(|(k,v)|found.get(k)==Some(v))
}

async fn verify(c:&Cross,p:&Plan) -> bool {
    // A Codeg update can change its registry pins. Re-read them before each install.
    for (k,v) in &p.target {
        if let Some(agent)=k.strip_suffix("_acp") {
            let Some(codeg)=&c.codeg else {return false};
            let current=installed(c).await;
            if current.get(k)==Some(v) {continue;}
            if current.get(k)!=p.before.get(k) {return false;}
            let Ok(req)=versions::Request::parse(json!({"agent":agent,"current":p.before[k],"target":v})) else {return false};
            if req.install(codeg).await.is_err() {return false;}
        }
    }
    matches_versions(c,&p.target).await
}

type Lines=tokio::io::Lines<BufReader<tokio::process::ChildStdout>>;

async fn read(lines:&mut Lines) -> String {
    timeout(Duration::from_secs(600),lines.next_line()).await.ok().and_then(|r|r.ok()).flatten().unwrap_or_default()
}

async fn command(rx:&mut mpsc::Receiver<String>, expected:&str) -> bool {
    matches!(timeout(Duration::from_secs(5400),rx.recv()).await, Ok(Some(s)) if s==expected)
}

async fn run_node(c:&Cross,updates:&versions::Updates,v:Value,mut rx:mpsc::Receiver<String>,local:&Mutex<Node>) -> Result<&'static str> {
    // The same guard gates local admissions, relay deliveries and the self-updater.
    // Status and transaction messages stay available during the reservation.
    let Some(m)=c.hub.maintenance.get() else {return Ok("rejected")};
    let Ok(guard)=timeout(Duration::from_secs(8),m.reserved.clone().write_owned()).await else {return Ok("busy")};
    if *guard || updates.status()["running"]==true || !idle(c).await {return Ok("busy");}
    let (plan,mut spec)=load(c,v["only"].as_str().unwrap_or_default()).await?;
    if json!(plan)!=v["plan"] {return Ok("stale");}
    spec["id"]=v["id"].clone();
    let python = match std::env::var_os("ONEHALL_RELEASE_PYTHON").map(PathBuf::from) {
        Some(path) if path.is_absolute() && path.is_file() => path,
        Some(_) => return Ok("rejected"),
        None => PathBuf::from(if cfg!(windows) {"python.exe"} else {"python3"}),
    };
    let mut cmd=tokio::process::Command::new(python);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    // On EOF the worker compensates locally. Do not kill it when the server exits.
    let mut child=cmd.args(["-I","-u","-c",include_str!("release_worker.py")])
        .env_remove("ONEHALL_CODEG_TOKEN").env_remove("ONEHALL_TOKEN")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn().map_err(|_|invalid("无法启动升级进程"))?;
    let mut input=child.stdin.take().unwrap();
    let mut lines=BufReader::new(child.stdout.take().unwrap()).lines();
    let mut data=serde_json::to_vec(&spec).unwrap();
    data.push(b'\n');
    if input.write_all(&data).await.is_err() || read(&mut lines).await!="ready" { return Ok("rejected"); }
    local.lock().unwrap().phase="ready";
    if command(&mut rx,"apply").await && idle(c).await && matches_versions(c,&plan.before).await {
        local.lock().unwrap().phase="applying";
        if input.write_all(b"apply\n").await.is_err() {return Ok("manual");}
        match read(&mut lines).await.as_str() {
            "applied" => {
                if verify(c,&plan).await {
                    local.lock().unwrap().phase="verified";
                    if command(&mut rx,"commit").await {
                        if input.write_all(b"commit\n").await.is_ok() && read(&mut lines).await=="committed" {
                            return Ok("committed");
                        }
                        return Ok("manual");
                    }
                }
            }
            "restored" if matches_versions(c,&plan.before).await => return Ok("restored"),
            _ => return Ok("manual"),
        }
    }
    if input.write_all(b"rollback\n").await.is_ok() && read(&mut lines).await=="restored" && matches_versions(c,&plan.before).await {
        return Ok("restored");
    }
    Ok("manual")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_only_selects_known_packages_and_digests() {
        let good=json!({"codeg":{"version":"0.56.0","sha256":"a".repeat(64)},"codex_acp":{"version":"2.16.0"}});
        assert_eq!(packages(good.to_string().as_bytes(),"codeg").unwrap().len(),1);
        for bad in [
            json!({"unknown":{"version":"1.2.3"}}),
            json!({"codeg":{"version":"1.2.3","sha256":"x".repeat(64)}}),
            json!({"codex_acp":{"version":"1.2.3","command":"override"}}),
            json!({"codex_acp":{"version":"1.2.3/.."}}),
        ] {assert!(packages(bad.to_string().as_bytes(),"all").is_err());}
    }

    struct Fake {
        calls:Mutex<Vec<String>>,
        fail:&'static str,
    }
    #[async_trait::async_trait]
    impl Transport for Fake {
        async fn invoke(&self,n:&Member,op:&str,v:Value)->Option<Value>{
            let mut calls=self.calls.lock().unwrap();
            if op=="release_step" {
                calls.push(format!("{} {}",n.plan.name,v["action"].as_str()?));
                return Some(json!(true));
            }
            let last=calls.last()?;
            if last==self.fail {
                return Some(json!(if last.ends_with("prepare") {"busy"} else {"restored"}));
            }
            if self.fail=="disconnect" && (last=="2 apply" || last=="2 rollback") {return None;}
            Some(json!(match last.split_once(' ')?.1 {
                "prepare"=>"ready","apply"=>"verified","commit"=>"committed","rollback"=>"restored",_=>unreachable!(),
            }))
        }
    }

    async fn simulate(fail:&'static str, expected:&str) -> Vec<String> {
        let t=Fake {calls:Mutex::default(),fail};
        let nodes:Vec<_>=(0..4).map(|i|Member {addr:None,plan:Plan {
            name:i.to_string(),id:i.to_string(),before:Versions::new(),target:Versions::new(),digest:String::new(),
        }}).collect();
        let job=Mutex::new(json!({"steps":[]}));
        assert_eq!(coordinate(&t,&nodes,"test","all",&job).await,expected);
        t.calls.into_inner().unwrap()
    }

    #[tokio::test]
    async fn preflight_precedes_all_mutations_and_commit_follows_all_checks() {
        let calls=simulate("","success").await;
        assert_eq!(calls.len(),12);
        for (chunk,action) in calls.chunks(4).zip(["prepare","apply","commit"]) {
            assert!(chunk.iter().all(|s|s.ends_with(action)));
        }
        let refused=simulate("2 prepare","rolled_back").await;
        assert_eq!(refused,["0 prepare","1 prepare","2 prepare","1 rollback","0 rollback"]);
    }

    #[tokio::test]
    async fn failed_node_restores_itself_and_previous_nodes_unwind_in_reverse() {
        let calls=simulate("2 apply","rolled_back").await;
        assert_eq!(&calls[7..],["3 rollback","1 rollback","0 rollback"]);
        let uncertain=simulate("disconnect","manual").await;
        assert_eq!(&uncertain[7..],["3 rollback","2 rollback","1 rollback","0 rollback"]);
    }
}
