//! The verified workspace-scoped TUI subset. Keep it default-deny:
//! Codex has native methods whose tools run outside the selected executor.

use std::future::Future;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::message_json;

const MAX_PENDING_REQUESTS: usize = 64;
const DENIED: &str = "This action is unavailable in a workspace-scoped Codex UI";
pub(super) const WORKER_UNAVAILABLE: &str =
    "worker execution connection is unavailable; retry after reconnect or confirm its stop";

#[derive(Debug)]
pub(super) enum Admission {
    Observe,
    InitialStart,
    Turn,
    PromptReply(Value),
}

pub(super) struct Connection {
    thread_id: Option<String>,
    worktree: PathBuf,
    pending: Vec<Value>,
    initial_start: bool,
}

impl Connection {
    pub(super) fn new(thread_id: Option<&str>, worktree: &Path, initial_start: bool) -> Self {
        Self {
            thread_id: thread_id.map(str::to_owned),
            worktree: worktree.to_owned(),
            pending: Vec::new(),
            initial_start,
        }
    }

    pub(super) fn bind_started_thread(&mut self, thread_id: &str) {
        if self.thread_id.is_none() {
            self.thread_id = Some(thread_id.to_owned());
        }
    }

    pub(super) async fn admit(
        &mut self,
        message: &mut Message,
        worker_ready: Option<impl Future<Output = bool>>,
    ) -> Result<Admission, Option<Message>> {
        let admitted = self.restrict_request(message)?;
        if matches!(admitted, Admission::Turn | Admission::PromptReply(_))
            && let Some(ready) = worker_ready
            && !ready.await
        {
            return Err(Some(
                unavailable_reply(message).unwrap_or_else(|| self.reply_warning(false)),
            ));
        }
        Ok(admitted)
    }

    pub(super) fn restrict_request(
        &mut self,
        message: &mut Message,
    ) -> Result<Admission, Option<Message>> {
        if !is_rpc(message) {
            return Ok(Admission::Observe);
        }
        let mut frame = message_json(message).filter(Value::is_object).ok_or(None)?;
        if !frame
            .as_object()
            .is_some_and(|frame| frame.contains_key("method"))
        {
            return self
                .pending_reply(&frame)
                .map(Admission::PromptReply)
                .ok_or(None);
        }
        if !self.allow_client_request(&mut frame) {
            return Err(reject_request(&frame, DENIED));
        }
        let admission = match frame["method"].as_str() {
            Some("thread/start") => {
                self.initial_start = false;
                Admission::InitialStart
            }
            Some("turn/start" | "turn/steer") => Admission::Turn,
            _ => Admission::Observe,
        };
        *message = Message::Text(frame.to_string().into());
        Ok(admission)
    }

    fn pending_reply(&self, frame: &Value) -> Option<Value> {
        if frame.get("result").is_some() == frame.get("error").is_some() {
            return None;
        }
        frame
            .get("id")
            .filter(|id| self.pending.contains(id))
            .cloned()
    }

    pub(super) fn reply_forwarded(&mut self, id: &Value) {
        self.pending.retain(|pending| pending != id);
    }

    pub(super) fn reply_warning(&self, uncertain: bool) -> Message {
        // Native warning is visible without reporting a turn failure or
        // convincing the client that the underlying request was resolved.
        let message = if uncertain {
            "Reply delivery is unconfirmed. Check the pending request after reconnecting; CoCo did not retry it."
        } else {
            "Reply not sent: the worker is not ready. Resolve the pending request after reconnecting, or cancel the turn."
        };
        Message::Text(
            json!({
                "method": "warning",
                "params": {
                    "threadId": self.thread_id,
                    "message": message
                }
            })
            .to_string()
            .into(),
        )
    }

    fn allow_client_request(&self, frame: &mut Value) -> bool {
        let Some(method) = frame.get("method").and_then(Value::as_str) else {
            return false;
        };
        let params = &frame["params"];
        let bound = self.is_bound(params.get("threadId"));
        match method {
            "initialize"
            | "initialized"
            | "model/list"
            | "collaborationMode/list"
            | "configRequirements/read"
            | "account/rateLimits/read" => true,
            "account/read" => {
                frame["params"] = json!({"refreshToken":false});
                true
            }
            "config/read" => {
                // Needed for native TUI startup trust checks. Do not let a
                // client choose another project's configuration. Preserve
                // Codex's native trust evaluation at the bound path.
                frame["params"] = json!({"cwd":self.worktree,"includeLayers":params["includeLayers"].as_bool().unwrap_or(false)});
                true
            }
            "thread/read"
            | "thread/turns/list"
            | "thread/items/list"
            | "thread/unsubscribe"
            | "thread/readState/update"
            | "thread/backgroundTerminals/list" => bound,
            "thread/resume" if bound => {
                retain_params(frame, &["threadId", "excludeTurns", "initialTurnsPage"]);
                true
            }
            "thread/start" if self.initial_start && self.thread_id.is_none() => {
                if !frame.get("id").is_some_and(is_rpc_id) {
                    return false;
                }
                let Some(params) = frame.get_mut("params").and_then(Value::as_object_mut) else {
                    return false;
                };
                params.insert("cwd".into(), json!(self.worktree));
                params.remove("runtimeWorkspaceRoots");
                params.remove("environments"); // injected from this lease, if present
                true
            }
            "turn/start" if bound && text_input(params) => {
                // Ignore any client-selected routing and permission overrides.
                // The relay separately inserts the exact workspace environment.
                retain_params(
                    frame,
                    &["threadId", "input", "clientUserMessageId", "turnTrigger"],
                );
                true
            }
            "turn/steer" if bound && text_input(params) && has_id(params, "expectedTurnId") => {
                retain_params(
                    frame,
                    &["threadId", "input", "clientUserMessageId", "expectedTurnId"],
                );
                true
            }
            "turn/interrupt" if bound && has_id(params, "turnId") => {
                retain_params(frame, &["threadId", "turnId"]);
                true
            }
            _ => false,
        }
    }

    fn is_bound(&self, target: Option<&Value>) -> bool {
        self.thread_id
            .as_deref()
            .is_some_and(|bound| target.and_then(Value::as_str) == Some(bound))
    }

    pub(super) fn allow_server_frame(&mut self, message: &Message) -> bool {
        if !is_rpc(message) {
            return true;
        }
        let Some(frame) = message_json(message).filter(Value::is_object) else {
            return false;
        };
        let Some(method) = frame.get("method").and_then(Value::as_str) else {
            // Ordinary replies on this connection are to admitted requests.
            return frame.get("id").is_some_and(is_rpc_id);
        };
        let params = &frame["params"];
        let thread = params
            .get("threadId")
            .or_else(|| params.pointer("/thread/id"));
        let bound = self.is_bound(thread);
        if let Some(id) = frame.get("id") {
            if !bound
                || !is_rpc_id(id)
                || self.pending.len() >= MAX_PENDING_REQUESTS
                || self.pending.contains(id)
                || !matches!(
                    method,
                    "item/commandExecution/requestApproval"
                        | "item/fileChange/requestApproval"
                        | "item/tool/requestUserInput"
                )
            {
                return false;
            }
            self.pending.push(id.clone());
            return true;
        }
        if bound && method == "serverRequest/resolved" {
            self.pending
                .retain(|id| Some(id) != params.get("requestId"));
        }
        bound || (thread.is_none() && matches!(method, "account/rateLimits/updated"))
    }
}

pub(super) fn unavailable_reply(message: &Message) -> Option<Message> {
    let frame = message_json(message)?;
    // A response to a server request has no client request to answer.
    frame.get("method")?;
    reject_request(&frame, WORKER_UNAVAILABLE)
}

fn reject_request(frame: &Value, reason: &str) -> Option<Message> {
    let id = frame.get("id").filter(|id| is_rpc_id(id))?;
    Some(Message::Text(
        json!({"id":id,"error":{"code":-32600,"message":reason}})
            .to_string()
            .into(),
    ))
}

fn retain_params(frame: &mut Value, keys: &[&str]) {
    if let Some(params) = frame["params"].as_object_mut() {
        params.retain(|key, _| keys.contains(&key.as_str()));
    }
}

fn text_input(params: &Value) -> bool {
    params["input"].as_array().is_some_and(|items| {
        !items.is_empty()
            && items
                .iter()
                .all(|item| item["type"] == "text" && item["text"].is_string())
    })
}

fn has_id(params: &Value, key: &str) -> bool {
    params[key].as_str().is_some_and(|id| !id.is_empty())
}

fn is_rpc_id(id: &Value) -> bool {
    id.is_i64() || id.is_u64() || id.as_str().is_some_and(|s| s.len() <= 256)
}

fn is_rpc(message: &Message) -> bool {
    matches!(message, Message::Text(_) | Message::Binary(_))
}

#[cfg(test)]
mod tests;
