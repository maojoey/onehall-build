//! The operations a member's run (through the MCP bridge) and the owner use on
//! top of the engine. The server decides who may call which.
use super::engine::{Engine, HQ_ALIAS};
use super::files::{describe, resolve_in};
use super::model::*;
use super::store::{self, Item, Outbox};
use crate::error::HallError;
use serde_json::{json, Value};
use std::{path::Path, time::Duration};

impl Engine {
    pub async fn status(&self, request_id: &str) -> Result<Outbox, HallError> {
        store::get_outbox(&self.db, request_id)
            .await?
            .ok_or_else(|| HallError::not_found("No such request"))
    }

    /// Waits until the request ends or `timeout` runs out. Whatever happens,
    /// the same id can be asked again; a timeout is not a failure.
    pub async fn wait(&self, request_id: &str, timeout: Duration) -> Result<Outbox, HallError> {
        let deadline = tokio::time::Instant::now() + timeout.min(Duration::from_secs(600));
        loop {
            let row = self.status(request_id).await?;
            // Over only when the result files are here too.
            if (is_terminal(&row.status) && row.result_pending == 0) || tokio::time::Instant::now() >= deadline {
                return Ok(row);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// A member hands back the result of the item its run belongs to.
    pub async fn reply(
        &self,
        item_id: &str,
        text: &str,
        files: &[String],
        cwd: &Path,
    ) -> Result<(), HallError> {
        let item = store::get_item(&self.db, item_id).await?;
        if item.status != "running" {
            return Err(invalid("That work is no longer running"));
        }
        if text.chars().count() > MAX_BODY * 4 {
            return Err(invalid("The reply is too long"));
        }
        let roots = [cwd.to_path_buf(), self.data_dir.join("cross-files")];
        let sources = describe(resolve_in(&roots, files)?, &self.xfers.limits).await?;
        let refs: Vec<FileRef> = self.xfers.refs_for(sources);
        store::set_reply(&self.db, item_id, text, &serde_json::to_string(&refs).unwrap_or_else(|_| "[]".into())).await
    }

    /// Halls this hall can name as a target.
    pub async fn halls(&self) -> Result<Value, HallError> {
        let me = self.me().await?;
        let online = self.net.online();
        let mut halls: Vec<Value> = vec![json!({"hallId": me.hall_id, "name": me.name, "self": true, "online": true})];
        if me.role == "hq" {
            for p in store::list_peers(&self.db).await?.into_iter().filter(|p| p.enabled) {
                halls.push(json!({"hallId": p.hall_id, "name": p.name, "self": false, "online": online.contains(&p.name)}));
            }
        } else {
            // A branch learns the rest from the headquarters.
            match self.query(HQ_ALIAS, "halls").await {
                Ok(v) => {
                    if let Some(name) = v["name"].as_str() {
                        halls.push(json!({"hallId": v["hallId"], "name": name, "alias": HQ_ALIAS, "self": false, "online": true, "role": "hq"}));
                    }
                    if let Some(peers) = v["peers"].as_array() {
                        let link = store::load_link(&self.db).await?;
                        for peer in peers {
                            let Some(name) = peer["name"].as_str() else { continue };
                            let Some(id) = peer["hallId"].as_str() else { continue };
                            if link.as_ref().is_some_and(|link| link.hall_id == id) || name == me.name {
                                continue;
                            }
                            halls.push(json!({"hallId": id, "name": name, "self": false, "online": true}));
                        }
                    } else if let Some(names) = v["halls"].as_array() {
                        // Older headquarters advertise only names.
                        for name in names.iter().filter_map(Value::as_str).filter(|name| *name != me.name) {
                            halls.push(json!({"name": name, "self": false, "online": true}));
                        }
                    }
                }
                Err(e) => halls.push(json!({"unreachable": e.message})),
            }
        }
        Ok(json!(halls))
    }

    /// Members of this hall, or of another hall (asked over the link).
    pub async fn members(&self, hall: Option<&str>) -> Result<Value, HallError> {
        let me = self.me().await?;
        match hall.map(str::trim).filter(|h| !h.is_empty() && *h != me.name) {
            None => Ok(json!(self.local_members().await?)),
            Some(h) => self.query(h, "members").await,
        }
    }

    /// The owner's cancel of a waiting or running item of this hall.
    pub async fn owner_cancel(&self, item_id: &str, expected_revision: i64) -> Result<Item, HallError> {
        let item = store::get_item(&self.db, item_id).await?;
        if item.revision != expected_revision {
            return Err(conflict());
        }
        self.stop_item(&item, false).await?;
        self.sync_local(item_id).await?;
        store::get_item(&self.db, item_id).await
    }
}
