import { useEffect, useRef, useState } from "react"
import { call, type Hall } from "./api"
import { Badge, Card, Err, message, useLoad, usePollWhile } from "./ui"

type Site = { name: string; hallId: string | null; online: boolean }
type Plan = { id: string; name: string; digest: string; before: Record<string, string>; target: Record<string, string> }
type Step = { name: string; action: string; state: string }
type Job = { id: string; running: boolean; current?: Step; steps: Step[]; result?: string }
const labels: Record<string, string> = {
  codeg: "Codeg", claude_code: "Claude Code CLI", codex: "Codex CLI", antigravity: "Antigravity CLI",
  claude_code_acp: "Claude Code ACP", codex_acp: "Codex ACP", antigravity_acp: "Antigravity ACP",
  prepare: "预检", apply: "安装与核验", rollback: "回退", commit: "确认",
  ready: "就绪", verified: "已核验", restored: "已恢复", committed: "已完成",
  busy: "存在活动任务或维护", stale: "版本或清单已变化", rejected: "预检未通过，请检查升级包和运行环境",
  unknown: "无法确认结果", success: "升级成功", rolled_back: "升级中止，未保留本次变更",
  manual: "结果未确认，请人工核对各堂版本和备份",
}
function changes(p: Plan) {
  return Object.keys(p.target).filter(k => p.target[k] !== p.before[k])
}
function describe(p: Plan, key: string) {
  return labels[key] + " " + p.before[key] + " → " + p.target[key]
}

export function Releases({ sites, hq, revision, refresh }: {
  sites: Site[]; hq: boolean; revision: number; refresh: () => void
}) {
  const [sending, send] = useState(false)
  const [error, fail] = useState<string | null>(null)
  const signature = JSON.stringify(sites)
  const status = useLoad(async () => Promise.all(sites.filter(s => s.online).map(async s => {
    const hall = s.hallId === null ? null : s.name
    const job = await call<Job | null>(hall, "cross", "release_status")
    return { hall, name: s.name, job: job?.id ? job : null }
  })), [signature, revision])
  const running = !!status.data?.some(s => s.job?.running)
  usePollWhile(running || !!status.error, status.reload, 2500)
  const previous = useRef(false)
  useEffect(() => {
    if (previous.current && !running) refresh()
    previous.current = running
  }, [running, refresh])
  const plans = useLoad(async () => {
    if (running) return []
    return Promise.all(sites.map(async s => {
      const hall = s.hallId === null ? null : s.name
      if (!s.online) return { hall, name: s.name, reason: "离线", plan: null }
      try {
        const plan = await call<Plan | null>(hall, "cross", "release_plan")
        return { hall, name: s.name, plan: plan?.digest ? plan : null, reason: "未配置升级清单" }
      } catch (e) {
        return { hall, name: s.name, reason: message(e), plan: null }
      }
    }))
  }, [signature, revision, running])
  const list = plans.data ?? []
  const ready = list.flatMap(s => s.plan ? [s.plan] : [])
  const same = ready.every(p => JSON.stringify(p.target) === JSON.stringify(ready[0].target))
  const blocked = sending || running || !status.data || !!status.error
  const reason = sites.some(s => !s.online) ? "有堂离线，无法统一升级" : sites.length !== 4 ? "需要总堂和三个启用的分堂" : ready.length !== 4 ? "等待四堂全部在线并配置清单"
    : !same ? "各堂目标版本不一致" : !ready.some(p => changes(p).length) ? "四堂已达到目标版本" : ""
  async function start(hall: Hall, selected: Plan[], only: string) {
    const fleet = selected.length === 4
    const confirmed = selected.map(p => ({
      ...p, before: only === "all" ? p.before : { [only]: p.before[only] },
      target: only === "all" ? p.target : { [only]: p.target[only] },
    }))
    const summary = confirmed.map(p => p.name + " · " + (changes(p).map(k => describe(p,k)).join("，") || "无需变更")).join("\n")
    if (!window.confirm(summary + "\n\n升级期间暂停接单，可能重启 Codeg。请先保存工作并关闭独立会话。核验失败将尝试回退。确认继续？")) return
    send(true)
    fail(null)
    try {
      await call(hall, "cross", "release_start", { fleet, only, plans: confirmed })
      status.reload()
    } catch (e) {
      fail(message(e))
    } finally {
      send(false)
    }
  }
  return <Card title="升级计划" desc="使用各堂本地已核准的升级包。四堂先全部预检，再逐堂安装和核验。"
    actions={hq && <button className="primary" disabled={blocked || !!reason} onClick={() => start(null, ready, "all")}>四堂一键升级</button>}>
    <Err text={error ?? status.error} />
    {status.data?.map(({ name, job }) => job && <div className="release-job" key={name} role="status">
      <strong>{name} · {job.running ? job.current ? job.current.name + " " + labels[job.current.action] : "准备中" : labels[job.result ?? "unknown"]}</strong>
      <small>任务 {job.id}</small>
      <div>{job.steps.map((s,i) => <Badge key={i} tone={["ready","verified","committed","restored"].includes(s.state) ? "ok" : "warn"}>
        {s.name} · {labels[s.action]} · {labels[s.state] ?? "待核实"}</Badge>)}</div>
    </div>)}
    {!running && <>
      {hq && reason && <p className="sub">{reason}</p>}
      {list.map(({ hall, name, plan, reason }) => <div className="release-line" key={name}>
        <strong>{name}</strong>
        {!plan ? <span className="sub">{reason}</span> : !changes(plan).length ? <Badge tone="ok">已达到目标版本</Badge>
          : changes(plan).map(k => <button key={k} className="sm" disabled={blocked} onClick={() => start(hall,[plan],k)}>
            {describe(plan,k)}</button>)}
      </div>)}
    </>}
  </Card>
}
