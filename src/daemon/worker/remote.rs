//! Additional native thread-load checks for an explicitly placed workspace.

use super::*;

impl CodexWorker {
    pub(super) async fn clear_stopped_remote_terminals(
        &self,
        thread_id: &str,
        expected: &WorkerExecutionEnvironment,
    ) -> Result<(), WorkerError> {
        use std::time::Duration;
        use tokio::time::{sleep, timeout};

        timeout(Duration::from_secs(5), async {
            let native = self.read_thread(thread_id).await?;
            verify_binding(&native, thread_id, &expected.cwd)?;
            if native.status == CodexThreadStatus::NotLoaded
                || self.background_terminal_count(thread_id).await? == 0
            {
                return Ok(());
            }
            // Only clear handles belonging to the reviewed thread with the
            // old remote selection, after the worker has confirmed its stop.
            self.verify_placement_selection(thread_id, expected).await?;
            self.client
                .request(
                    "thread/backgroundTerminals/clean",
                    json!({"threadId": thread_id}),
                )
                .await
                .map_err(WorkerError::runtime)?;
            loop {
                if self.background_terminal_count(thread_id).await? == 0 {
                    return Ok(());
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .map_err(WorkerError::runtime)?
    }

    pub(super) async fn check_placement_resume_target(
        &self,
        thread_id: &str,
        cwd: &Path,
    ) -> Result<(), WorkerError> {
        let native = self.read_thread(thread_id).await?;
        verify_binding(&native, thread_id, cwd)?;
        if !matches!(
            native.status,
            CodexThreadStatus::Idle | CodexThreadStatus::NotLoaded
        ) {
            return Err(unexpected_resume_status());
        }
        Ok(())
    }

    pub(super) async fn verify_placement_selection(
        &self,
        thread_id: &str,
        expected: &WorkerExecutionEnvironment,
    ) -> Result<(), WorkerError> {
        let read = self
            .client
            .request(
                "thread/read",
                json!({"threadId": thread_id, "includeTurns": false}),
            )
            .await
            .map_err(WorkerError::runtime)?;
        let native = decode_thread_read_response(read.clone())?;
        verify_binding(&native, thread_id, &expected.cwd)?;
        if native.status != CodexThreadStatus::Idle {
            return Err(unexpected_resume_status());
        }
        verify_selection(&read, expected)
    }
}

fn verify_binding(native: &NativeThread, thread_id: &str, cwd: &Path) -> Result<(), WorkerError> {
    if native.id != thread_id {
        return Err(WorkerError::ThreadIdMismatch {
            expected: thread_id.to_owned(),
            actual: native.id.clone(),
        });
    }
    if native.cwd != cwd {
        return Err(WorkerError::CwdMismatch {
            expected: cwd.to_owned(),
            actual: native.cwd.clone(),
        });
    }
    Ok(())
}

pub(super) fn verify_selection(
    read: &Value,
    expected: &WorkerExecutionEnvironment,
) -> Result<(), WorkerError> {
    let selection = with_environment(json!({}), Some(expected));
    if read.pointer("/thread/environments") != selection.get("environments") {
        return Err(WorkerError::InvalidThreadRead(
            "Codex did not confirm the exact workspace environment".into(),
        ));
    }
    Ok(())
}

pub(super) fn verify_passive_fork(
    started: &StartedThread,
    source: &str,
) -> Result<(), WorkerError> {
    let response = &started.response;
    let native = decode_thread_read_response(response.clone())?;
    verify_binding(&native, &started.id, &started.cwd)?;
    if native.forked_from_id.as_deref() != Some(source)
        || native.status != CodexThreadStatus::Idle
        || response
            .pointer("/thread/ephemeral")
            .and_then(Value::as_bool)
            != Some(false)
        || !response
            .pointer("/thread/path")
            .and_then(Value::as_str)
            .is_some_and(|path| Path::new(path).is_absolute())
        || !response
            .pointer("/thread/environments")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    {
        return Err(WorkerError::InvalidThreadRead(
            "Codex did not confirm an idle, saved fork without a selected executor".into(),
        ));
    }
    Ok(())
}

pub(super) fn unexpected_resume_status() -> WorkerError {
    WorkerError::InvalidThreadRead(
        "execution placement requires an idle or unloaded thread to resume".into(),
    )
}

/// Request overrides have higher precedence than native CLI flags. Preserve
/// unrelated features but prevent these two host-local paths from reopening.
pub(super) fn constrain_native_config(mut config: Value) -> Result<Value, WorkerError> {
    if config.is_null() {
        config = json!({});
    }
    let config_map = config
        .as_object_mut()
        .ok_or(WorkerError::InvalidResponse("thread config"))?;
    let settings = config_map.entry("features").or_insert_with(|| json!({}));
    let features = settings
        .as_object_mut()
        .ok_or(WorkerError::InvalidResponse("thread config features"))?;
    features.insert("goals".into(), json!(false));
    features.insert("hooks".into(), json!(false));
    config_map.remove("features.goals");
    config_map.remove("features.hooks");
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placed_fork_requires_a_saved_idle_child_without_an_environment() {
        let response = json!({
            "cwd": "/fixtures/child",
            "thread": {
                "id": "child", "cwd": "/fixtures/child", "forkedFromId": "parent",
                "path": "/fixtures/sessions/rollout-child.jsonl", "ephemeral": false,
                "status": {"type": "idle"}, "environments": [],
            },
        });
        let check = |response| {
            let started = decode_thread_response(response, Path::new("/fixtures/child")).unwrap();
            verify_passive_fork(&started, "parent")
        };
        check(response.clone()).unwrap();
        for (field, wrong) in [
            ("forkedFromId", json!("other")),
            ("cwd", json!("/fixtures/parent")),
            ("path", Value::Null),
            ("ephemeral", json!(true)),
            ("status", json!({"type":"active", "activeFlags":[]})),
            ("environments", json!([{"environmentId":"local"}])),
        ] {
            let mut inconsistent = response.clone();
            inconsistent["thread"][field] = wrong;
            assert!(
                check(inconsistent).is_err(),
                "accepted inconsistent {field}"
            );
        }
    }

    #[test]
    fn remote_config_cannot_reenable_automatic_or_host_local_actions() {
        let config = constrain_native_config(json!({
            "features": {"goals": true, "hooks": true, "other": true},
            "features.goals": true,
            "features.hooks": true,
            "model_reasoning_effort": "high",
        }))
        .unwrap();
        assert_eq!(
            config,
            json!({
                "features": {"goals": false, "hooks": false, "other": true},
                "model_reasoning_effort": "high",
            })
        );
        assert!(constrain_native_config(json!({"features": false})).is_err());
    }

    #[test]
    fn remote_resume_requires_the_full_exact_environment_selection() {
        let expected = WorkerExecutionEnvironment {
            environment_id: "pinned".into(),
            cwd: PathBuf::from("/test/worktree"),
            runtime_workspace_roots: vec![PathBuf::from("/test/worktree")],
        };
        let exact = json!({"environmentId": "pinned", "cwd": "/test/worktree", "runtimeWorkspaceRoots": ["/test/worktree"]});
        assert!(verify_selection(&json!({"thread": {"environments": [exact]}}), &expected).is_ok());
        for wrong in [
            json!(null),
            json!([]),
            json!([exact, exact]),
            json!([{"environmentId": "pinned", "cwd": "/elsewhere", "runtimeWorkspaceRoots": ["/test/worktree"]}]),
            json!([{"environmentId": "local", "cwd": "/test/worktree", "runtimeWorkspaceRoots": ["/test/worktree"]}]),
        ] {
            assert!(
                verify_selection(&json!({"thread": {"environments": wrong}}), &expected).is_err()
            );
        }
    }
}
