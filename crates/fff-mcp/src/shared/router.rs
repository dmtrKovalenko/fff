use std::collections::HashMap;

use rmcp::model::ProtocolVersion;
use serde_json::{Value, json};

use crate::server::SESSION_META;

pub(super) struct Route {
    pub session: u64,
    pub id: Value,
    pub generation: u64,
}

#[derive(Default)]
pub(super) struct Router {
    next_id: u64,
    pending: HashMap<u64, Route>,
    by_session: HashMap<(u64, String), u64>,
    tokens: HashMap<u64, (u64, Value)>,
}

impl Router {
    // Gives a session request a server-wide id and tags it with the session.
    // Fails for a cursor issued by an earlier child.
    pub fn request(
        &mut self,
        session: u64,
        mut msg: Value,
        generation: u64,
    ) -> Result<(u64, Value), String> {
        if let Some(cursor) = msg.pointer_mut("/params/arguments/cursor") {
            *cursor = json!(child_cursor(cursor, generation)?);
        }
        if let Some(params) = msg.get_mut("params").and_then(Value::as_object_mut) {
            let meta = params.entry("_meta").or_insert_with(|| json!({}));
            if let Some(meta) = meta.as_object_mut() {
                meta.insert(SESSION_META.into(), json!(session.to_string()));
            }
        }
        self.next_id += 1;
        let id = self.next_id;
        let original = std::mem::replace(&mut msg["id"], json!(id));
        if let Some(token) = msg.pointer_mut("/params/_meta/progressToken") {
            let token = std::mem::replace(token, json!(id));
            self.tokens.insert(id, (session, token));
        }
        self.by_session.insert((session, id_key(&original)), id);
        let route = Route {
            session,
            id: original,
            generation,
        };
        self.pending.insert(id, route);
        Ok((id, msg))
    }

    pub fn cancel(&self, session: u64, mut msg: Value) -> Option<Value> {
        let request = msg.pointer("/params/requestId")?;
        let id = *self.by_session.get(&(session, id_key(request)))?;
        msg["params"]["requestId"] = json!(id);
        Some(msg)
    }

    pub fn forget(&mut self, id: u64) -> Option<Route> {
        let route = self.pending.remove(&id)?;
        self.by_session.remove(&(route.session, id_key(&route.id)));
        self.tokens.remove(&id);
        Some(route)
    }

    pub fn response(&mut self, mut msg: Value) -> Option<(u64, Value)> {
        let route = self.forget(msg.get("id")?.as_u64()?)?;
        let texts = msg
            .pointer_mut("/result/content")
            .and_then(Value::as_array_mut);
        for text in texts
            .into_iter()
            .flatten()
            .filter_map(|c| c.get_mut("text"))
        {
            if let Some(body) = text.as_str() {
                *text = json!(public_cursors(body, route.generation));
            }
        }
        msg["id"] = route.id;
        Some((route.session, msg))
    }

    // Targeted notifications go to their session; None means broadcast.
    pub fn notification(&self, mut msg: Value) -> (Option<u64>, Value) {
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let target = match method {
            "notifications/progress" => msg
                .pointer("/params/progressToken")
                .and_then(Value::as_u64)
                .and_then(|id| self.tokens.get(&id))
                .map(|(session, token)| (*session, "progressToken", token.clone())),
            "notifications/cancelled" => msg
                .pointer("/params/requestId")
                .and_then(Value::as_u64)
                .and_then(|id| self.pending.get(&id))
                .map(|route| (route.session, "requestId", route.id.clone())),
            _ => None,
        };
        match target {
            Some((session, field, original)) => {
                msg["params"][field] = original;
                (Some(session), msg)
            }
            None => (None, msg),
        }
    }

    pub fn drop_session(&mut self, session: u64) {
        let ids: Vec<u64> = (self.pending.iter())
            .filter(|(_, route)| route.session == session)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.forget(id);
        }
    }

    pub fn drop_generation(&mut self, generation: u64) -> Vec<Route> {
        let ids: Vec<u64> = (self.pending.iter())
            .filter(|(_, route)| route.generation == generation)
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter().filter_map(|id| self.forget(id)).collect()
    }
}

// Same rule as rmcp's server handshake, applied per session.
pub(super) fn negotiate(init: &Value, requested: Option<&Value>) -> Result<Value, String> {
    let parse = |value: Option<&Value>| -> Result<ProtocolVersion, String> {
        serde_json::from_value(value.cloned().unwrap_or_default()).map_err(|e| e.to_string())
    };
    let server = parse(init.get("protocolVersion"))?;
    let peer = parse(requested)?;
    let version = match peer.partial_cmp(&server) {
        Some(std::cmp::Ordering::Less) => peer,
        Some(_) => server,
        None => return Err(format!("unsupported protocol version {peer}")),
    };
    let mut result = init.clone();
    result["protocolVersion"] = json!(version.as_str());
    Ok(result)
}

fn public_cursors(text: &str, generation: u64) -> String {
    text.split_inclusive('\n')
        .map(|line| {
            let body = line.trim_end_matches('\n');
            match body.strip_prefix("cursor: ") {
                Some(id) if !id.is_empty() && !id.contains(' ') => {
                    format!("cursor: {generation}-{id}{}", &line[body.len()..])
                }
                _ => line.to_owned(),
            }
        })
        .collect()
}

fn child_cursor(cursor: &Value, generation: u64) -> Result<Value, String> {
    let Some((issued, id)) = cursor.as_str().and_then(|c| c.split_once('-')) else {
        return Ok(cursor.clone());
    };
    match issued.parse::<u64>() {
        Ok(issued) if issued == generation => Ok(json!(id)),
        Ok(_) => Err(
            "this cursor is from a shared fff-mcp that has restarted; search again without it"
                .into(),
        ),
        Err(_) => Ok(cursor.clone()),
    }
}

fn id_key(id: &Value) -> String {
    id.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: Value, token: Option<&str>) -> Value {
        let mut msg = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "grep", "arguments": {}}});
        if let Some(token) = token {
            msg["params"]["_meta"] = json!({"progressToken": token});
        }
        msg
    }

    #[test]
    fn same_ids_from_two_sessions_get_distinct_server_ids() {
        let mut router = Router::default();
        let (a, to_server_a) = router.request(1, call(json!(1), None), 1).unwrap();
        let (b, to_server_b) = router.request(2, call(json!(1), None), 1).unwrap();
        assert_ne!(to_server_a["id"], to_server_b["id"]);
        assert_eq!(to_server_a["params"]["_meta"][SESSION_META], "1");
        assert_eq!(to_server_b["params"]["_meta"][SESSION_META], "2");
        let (session, reply) = router
            .response(json!({"jsonrpc": "2.0", "id": b, "result": {}}))
            .unwrap();
        assert_eq!((session, reply["id"].clone()), (2, json!(1)));
        let (session, _) = router
            .response(json!({"jsonrpc": "2.0", "id": a, "result": {}}))
            .unwrap();
        assert_eq!(session, 1);
        assert!(
            router
                .response(json!({"jsonrpc": "2.0", "id": a, "result": {}}))
                .is_none()
        );
    }

    #[test]
    fn progress_and_cancel_are_mapped_both_ways() {
        let mut router = Router::default();
        let (a, sent_a) = router.request(1, call(json!("x"), Some("p")), 1).unwrap();
        let (_, sent_b) = router.request(2, call(json!("x"), Some("p")), 1).unwrap();
        assert_ne!(
            sent_a["params"]["_meta"]["progressToken"],
            sent_b["params"]["_meta"]["progressToken"]
        );

        let progress = json!({"method": "notifications/progress", "params": {"progressToken": a, "progress": 1}});
        let (target, msg) = router.notification(progress);
        assert_eq!(
            (target, msg["params"]["progressToken"].clone()),
            (Some(1), json!("p"))
        );

        let cancel = json!({"method": "notifications/cancelled", "params": {"requestId": "x"}});
        assert_eq!(
            router.cancel(1, cancel.clone()).unwrap()["params"]["requestId"],
            json!(a)
        );
        assert!(router.cancel(3, cancel).is_none());

        let cancelled = json!({"method": "notifications/cancelled", "params": {"requestId": a}});
        let (target, msg) = router.notification(cancelled);
        assert_eq!(
            (target, msg["params"]["requestId"].clone()),
            (Some(1), json!("x"))
        );
        assert_eq!(
            router
                .notification(json!({"method": "notifications/tools/list_changed"}))
                .0,
            None
        );
    }

    #[test]
    fn lost_server_and_closed_session_release_their_requests() {
        let mut router = Router::default();
        router.request(1, call(json!(1), Some("p")), 1).unwrap();
        let (kept, _) = router.request(2, call(json!(2), None), 2).unwrap();
        let lost = router.drop_generation(1);
        assert_eq!(
            lost.iter()
                .map(|r| (r.session, r.id.clone()))
                .collect::<Vec<_>>(),
            [(1, json!(1))]
        );
        assert!(router.tokens.is_empty());
        router.drop_session(2);
        assert!(router.pending.is_empty() && router.by_session.is_empty());
        assert!(router.forget(kept).is_none());
    }

    #[test]
    fn cursors_carry_the_child_generation() {
        let mut router = Router::default();
        let (id, _) = router.request(1, call(json!(1), None), 3).unwrap();
        let text = "a.rs\ncursor: 7\nmore\n\ncursor: 8";
        let reply = json!({"id": id, "result": {"content": [{"type": "text", "text": text}]}});
        let (_, reply) = router.response(reply).unwrap();
        assert_eq!(
            reply["result"]["content"][0]["text"],
            "a.rs\ncursor: 3-7\nmore\n\ncursor: 3-8"
        );

        let mut next = call(json!(2), None);
        next["params"]["arguments"]["cursor"] = json!("3-7");
        let (_, sent) = router.request(1, next.clone(), 3).unwrap();
        assert_eq!(sent["params"]["arguments"]["cursor"], "7");
        assert!(
            router
                .request(1, next, 4)
                .unwrap_err()
                .contains("restarted")
        );
    }

    #[test]
    fn protocol_version_follows_the_host() {
        let init = json!({"protocolVersion": "2025-11-25", "capabilities": {"tools": {}}});
        let version = |requested: &str| {
            negotiate(&init, Some(&json!(requested))).map(|r| r["protocolVersion"].clone())
        };
        assert_eq!(version("2024-11-05").unwrap(), "2024-11-05");
        assert_eq!(version("2025-11-25").unwrap(), "2025-11-25");
        assert_eq!(version("2099-01-01").unwrap(), "2025-11-25");
        assert_eq!(
            negotiate(&init, Some(&json!("2024-11-05"))).unwrap()["capabilities"],
            init["capabilities"]
        );
    }
}
