//! `onehall join <code>` and `onehall token`: talk to the service installed
//! on this machine as its owner (the token is read from the data directory,
//! never printed except by `onehall token`).
use crate::layout::{Layout, ServiceConfig};
use serde_json::{json, Value};
use std::{path::PathBuf, time::Duration};

fn layout(args: &mut Vec<String>) -> Layout {
    Layout::new(crate::take_flag(args, "--root").map(PathBuf::from).unwrap_or_else(crate::layout::default_root))
}

pub async fn owner_call(l: &Layout, cfg: &ServiceConfig, op: &str, body: Value) -> Result<Value, String> {
    let token = l.token()?;
    let c = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().map_err(|e| e.to_string())?;
    let res = c
        .post(format!("{}/cross/{op}", cfg.local_url()))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("the service does not answer at {}: {e}", cfg.local_url()))?;
    let status = res.status();
    let v: Value = res.json().await.unwrap_or(Value::Null);
    if status.is_success() {
        Ok(v)
    } else {
        Err(v["message"].as_str().unwrap_or("the request failed").to_owned())
    }
}

pub async fn join(mut args: Vec<String>) -> i32 {
    let l = layout(&mut args);
    let tier = crate::take_flag(&mut args, "--tier");
    let Some(code) = args.first().cloned() else { crate::usage() };
    let go = async {
        let cfg = l.config()?;
        let r = owner_call(&l, &cfg, "join", json!({"code": code, "tier": tier})).await?;
        let hq = r["hq"].as_str().unwrap_or("").to_owned();
        let me = r["name"].as_str().unwrap_or("").to_owned();
        println!("joined headquarters {hq} as {me}");
        // Keep service.json in step with the name the code gave.
        let mut cfg = cfg.clone();
        if !me.is_empty() && cfg.name != me {
            cfg.name = me;
            l.save_config(&cfg)?;
        }
        // The link is dialled in the background: wait for the headquarters to show online.
        for _ in 0..30 {
            if let Ok(h) = owner_call(&l, &cfg, "halls", json!({})).await {
                if h.as_array().is_some_and(|a| a.iter().any(|x| x["name"] == hq.as_str() && x["online"] == true)) {
                    println!("connected: the headquarters is online");
                    return Ok::<(), String>(());
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err("linked, but the headquarters is not reachable yet; check that this machine can open its address".to_owned())
    };
    match go.await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

pub fn token(mut args: Vec<String>) -> i32 {
    let l = layout(&mut args);
    match l.token() {
        Ok(t) => {
            println!("{t}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}
