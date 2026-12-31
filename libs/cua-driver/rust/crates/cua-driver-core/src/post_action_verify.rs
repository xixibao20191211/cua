// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Opt-in single-round-trip post-action verification (`screenshot_after` and
//! `include_tree`).
//!
//! Both flags default to `false`, keep the advertised `ActionResult`
//! `structuredContent` contract unchanged, and delegate observation through the
//! same session's `get_window_state` / `get_desktop_state` handler so snapshot
//! and capture ownership stays in one runtime authority.

use serde_json::{json, Map, Value};

use crate::{
    driver::Session,
    os::Os,
    protocol::{Content, ToolResult},
};

/// Optional boolean flag requesting a post-action screenshot in the same round trip.
pub const SCREENSHOT_AFTER_ARG: &str = "screenshot_after";

/// Optional boolean flag requesting a post-action window accessibility tree in the same round trip.
pub const INCLUDE_TREE_ARG: &str = "include_tree";

/// Action tools that accept [`SCREENSHOT_AFTER_ARG`] and [`INCLUDE_TREE_ARG`].
pub const POST_ACTION_VERIFY_TOOLS: &[&str] = &[
    "click",
    "hover",
    "scroll",
    "drag",
    "type_text",
    "press_key",
    "set_value",
    "set_window_frame",
    "invoke_menu",
];

/// Caller-selected post-action observation flags for one action call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PostActionVerify {
    pub screenshot_after: bool,
    pub include_tree: bool,
}

impl PostActionVerify {
    pub const fn requested(self) -> bool {
        self.screenshot_after || self.include_tree
    }
}

/// Whether `tool` advertises and accepts [`SCREENSHOT_AFTER_ARG`] / [`INCLUDE_TREE_ARG`].
pub fn accepts(tool: &str) -> bool {
    POST_ACTION_VERIFY_TOOLS.contains(&tool)
}

/// JSON schema for [`SCREENSHOT_AFTER_ARG`].
pub fn screenshot_after_schema() -> Value {
    json!({
        "type": "boolean",
        "default": false,
        "description": "Opt-in: capture and attach a post-action screenshot in the same round trip \
                        after a non-error action."
    })
}

/// JSON schema for [`INCLUDE_TREE_ARG`].
pub fn include_tree_schema() -> Value {
    json!({
        "type": "boolean",
        "default": false,
        "description": "Opt-in: read and attach the target window's post-action accessibility tree \
                        in the same round trip after a non-error action."
    })
}

fn invalid_arg(tool: &str, detail: String) -> ToolResult {
    ToolResult::error(format!("{tool}: {detail}"))
        .with_structured(json!({ "code": "invalid_arguments", "tool": tool, "detail": detail }))
}

fn parse_opt_bool(tool: &str, key: &str, value: Option<Value>) -> Result<bool, ToolResult> {
    match value {
        None => Ok(false),
        Some(Value::Bool(flag)) => Ok(flag),
        Some(other) => Err(invalid_arg(
            tool,
            format!("{key} must be a boolean, got {other}"),
        )),
    }
}

/// Validate and remove [`SCREENSHOT_AFTER_ARG`] and [`INCLUDE_TREE_ARG`] from
/// `args` before action decoding so `#[serde(deny_unknown_fields)]` inputs see
/// only their native fields.
pub fn take_from_args(tool: &str, args: &mut Value) -> Result<PostActionVerify, ToolResult> {
    if !accepts(tool) {
        return Ok(PostActionVerify::default());
    }
    let (raw_shot, raw_tree) = match args.as_object_mut() {
        Some(fields) => (
            fields.remove(SCREENSHOT_AFTER_ARG),
            fields.remove(INCLUDE_TREE_ARG),
        ),
        None => (None, None),
    };
    let screenshot_after = parse_opt_bool(tool, SCREENSHOT_AFTER_ARG, raw_shot)?;
    let include_tree = parse_opt_bool(tool, INCLUDE_TREE_ARG, raw_tree)?;
    if include_tree && args.get("scope").and_then(Value::as_str) == Some("desktop") {
        return Err(invalid_arg(
            tool,
            "include_tree requires a window target and cannot be combined with scope:\"desktop\""
                .to_owned(),
        ));
    }
    Ok(PostActionVerify {
        screenshot_after,
        include_tree,
    })
}

fn first_text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .find_map(|item| match item {
            Content::Text { text, .. } if !text.trim().is_empty() => Some(text.trim().to_owned()),
            _ => None,
        })
        .unwrap_or_else(|| "observation failed".to_owned())
}

/// Execute the requested post-action observation through the owning `session`
/// and append its text/image content blocks to `result` without altering the
/// closed `ActionResult` `structuredContent`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn attach<B: Os>(
    session: &Session<B>,
    verify: PostActionVerify,
    desktop_scope: bool,
    display_id: &str,
    session_label: Option<&Value>,
    resolved_pid: Option<u32>,
    resolved_window_id: Option<u64>,
    result: &mut ToolResult,
) {
    if !verify.requested() || result.is_error == Some(true) {
        return;
    }

    let mut pid = resolved_pid;
    let mut window_id = resolved_window_id;
    if !desktop_scope && pid.is_none() {
        let os = session.os.clone();
        let exclusions = session.exclusions.clone();
        if let Ok(Ok(ctx)) = crate::desktop_state::spawn_blocking(move || {
            crate::active_context::read(&os, exclusions.as_deref())
        })
        .await
        {
            if !ctx.excluded {
                pid = ctx.frontmost_pid;
                window_id = window_id.or(ctx.frontmost_window_id);
            }
        }
    }

    let obs = if desktop_scope {
        let mut obs_args = Map::new();
        obs_args.insert("display_id".to_owned(), json!(display_id));
        if let Some(label) = session_label {
            obs_args.insert("session".to_owned(), label.clone());
        }
        session
            .run_step("get_desktop_state", Value::Object(obs_args))
            .await
    } else if let Some(target_pid) = pid {
        let mut obs_args = Map::new();
        obs_args.insert("pid".to_owned(), json!(target_pid));
        if let Some(wid) = window_id {
            obs_args.insert("window_id".to_owned(), json!(wid));
        }
        obs_args.insert(
            "include_screenshot".to_owned(),
            json!(verify.screenshot_after),
        );
        obs_args.insert(
            "include_accessibility_tree".to_owned(),
            json!(verify.include_tree),
        );
        if let Some(label) = session_label {
            obs_args.insert("session".to_owned(), label.clone());
        }
        session
            .run_step("get_window_state", Value::Object(obs_args))
            .await
    } else if verify.screenshot_after && !verify.include_tree {
        let mut obs_args = Map::new();
        obs_args.insert("display_id".to_owned(), json!(display_id));
        if let Some(label) = session_label {
            obs_args.insert("session".to_owned(), label.clone());
        }
        session
            .run_step("get_desktop_state", Value::Object(obs_args))
            .await
    } else {
        result.content.push(Content::text(
            "[post_action_verify] observation unavailable: no target or frontmost window could be resolved for include_tree",
        ));
        return;
    };

    if obs.is_error == Some(true) {
        let detail = first_text(&obs);
        result.content.push(Content::text(format!(
            "[post_action_verify] observation unavailable: {detail}"
        )));
    } else {
        result.content.extend(obs.content);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        action_record::ActionTransport,
        os::DeliveryOutcome,
        restrictions::PermissionMode,
        wire::{ToolDef, Wire},
    };
    use std::sync::{Arc, Mutex};

    #[test]
    fn defaults_to_off_and_strips_flags_from_args() {
        let mut args = json!({
            "pid": 42,
            "window_id": 7,
            "x": 100,
            "y": 50,
            "width": 800,
            "height": 600,
            "screenshot_after": true,
            "include_tree": false
        });
        let parsed = take_from_args("set_window_frame", &mut args).unwrap();
        assert_eq!(
            parsed,
            PostActionVerify {
                screenshot_after: true,
                include_tree: false,
            }
        );
        assert!(args.get(SCREENSHOT_AFTER_ARG).is_none());
        assert!(args.get(INCLUDE_TREE_ARG).is_none());
        let typed: cua_driver_contract::SetWindowFrameInput =
            serde_json::from_value(args).expect("stripped args deserialize into closed input");
        assert_eq!(typed.pid, 42);
        assert_eq!(typed.window_id, 7);

        let mut untouched = json!({"pid": 42});
        assert_eq!(
            take_from_args("click", &mut untouched).unwrap(),
            PostActionVerify::default()
        );
    }

    #[test]
    fn rejects_non_boolean_values_and_desktop_tree_combination() {
        for bad in [json!(null), json!(1), json!("yes"), json!([])] {
            let mut s = json!({"screenshot_after": bad.clone()});
            let err = take_from_args("click", &mut s).unwrap_err();
            assert_eq!(err.structured_content.unwrap()["code"], "invalid_arguments");

            let mut t = json!({"include_tree": bad});
            let err = take_from_args("click", &mut t).unwrap_err();
            assert_eq!(err.structured_content.unwrap()["code"], "invalid_arguments");
        }

        let mut desktop_tree = json!({
            "scope": "desktop",
            "x": 10,
            "y": 20,
            "include_tree": true
        });
        let err = take_from_args("click", &mut desktop_tree).unwrap_err();
        assert_eq!(err.structured_content.unwrap()["code"], "invalid_arguments");
    }

    type CallLog = Arc<Mutex<Vec<Value>>>;

    fn test_wire() -> (Arc<Wire>, CallLog, CallLog, CallLog) {
        let mut wire = Wire::for_batch_probes();
        let click_calls = Arc::new(Mutex::new(Vec::new()));
        let win_calls = Arc::new(Mutex::new(Vec::new()));
        let desk_calls = Arc::new(Mutex::new(Vec::new()));

        let c_log = click_calls.clone();
        wire.register_handler(
            ToolDef {
                name: "click".into(),
                description: "click probe".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "pid": {"type": "integer"},
                        "window_id": {"type": "integer"},
                        "x": {"type": "number"},
                        "y": {"type": "number"},
                        "scope": crate::tool_schema::scope_schema(),
                        "fail": {"type": "boolean"}
                    },
                    "additionalProperties": false
                }),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
            move |args| {
                let c_log = c_log.clone();
                async move {
                    c_log.lock().unwrap().push(args.clone());
                    if args["fail"] == true {
                        return ToolResult::error("click refused").with_structured(json!({
                            "code": "window_not_found",
                            "effect": "refused",
                            "status": "refused",
                            "refusal": {"code": "window_not_found", "message": "click refused"}
                        }));
                    }
                    let record =
                        DeliveryOutcome::untargeted(ActionTransport::AgentCursorOverlay).record;
                    ToolResult::text("Clicked target.").with_action_record(record)
                }
            },
        );

        let w_log = win_calls.clone();
        wire.register_handler(
            ToolDef {
                name: "get_window_state".into(),
                description: "window state probe".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "pid": {"type": "integer"},
                        "window_id": {"type": "integer"},
                        "include_screenshot": {"type": "boolean"},
                        "include_accessibility_tree": {"type": "boolean"}
                    },
                    "additionalProperties": false
                }),
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            move |args| {
                let w_log = w_log.clone();
                async move {
                    w_log.lock().unwrap().push(args.clone());
                    let mut content = Vec::new();
                    if args["include_accessibility_tree"] == true {
                        content.push(Content::text("[s00000001:0] button \"OK\""));
                    } else {
                        content.push(Content::text("capture_id: cap_after_1"));
                    }
                    if args["include_screenshot"] == true {
                        content.push(Content::image_png("cG5n".into()));
                    }
                    ToolResult {
                        content,
                        is_error: None,
                        structured_content: None,
                        action_record: None,
                    }
                }
            },
        );

        let d_log = desk_calls.clone();
        wire.register_handler(
            ToolDef {
                name: "get_desktop_state".into(),
                description: "desktop state probe".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "display_id": {"type": "string"}
                    },
                    "additionalProperties": false
                }),
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            move |args| {
                let d_log = d_log.clone();
                async move {
                    d_log.lock().unwrap().push(args);
                    ToolResult {
                        content: vec![
                            Content::text("desktop capture_id: cap_desk_1"),
                            Content::image_png("ZGVzaw==".into()),
                        ],
                        is_error: None,
                        structured_content: None,
                        action_record: None,
                    }
                }
            },
        );

        wire.mode = PermissionMode::Unrestricted;
        wire.register_session_tools();
        (Arc::new(wire), click_calls, win_calls, desk_calls)
    }

    #[tokio::test]
    async fn single_round_trip_attaches_opt_in_observation_and_keeps_closed_action_result() {
        let (wire, click_calls, win_calls, desk_calls) = test_wire();

        // 1. Default off: zero post-action observations.
        let plain = wire
            .invoke(
                "click",
                json!({"pid": 42, "window_id": 7, "x": 10, "y": 20}),
            )
            .await;
        assert_ne!(plain.is_error, Some(true));
        assert_eq!(win_calls.lock().unwrap().len(), 0);
        assert_eq!(plain.content.len(), 1);

        // 2. Opt-in screenshot_after + include_tree on window action.
        let verified = wire
            .invoke(
                "click",
                json!({
                    "pid": 42,
                    "window_id": 7,
                    "x": 10,
                    "y": 20,
                    "screenshot_after": true,
                    "include_tree": true
                }),
            )
            .await;
        assert_ne!(verified.is_error, Some(true));
        assert!(click_calls.lock().unwrap()[1]
            .get(SCREENSHOT_AFTER_ARG)
            .is_none());
        let w_args = win_calls.lock().unwrap()[0].clone();
        assert_eq!(w_args["pid"], 42);
        assert_eq!(w_args["window_id"], 7);
        assert_eq!(w_args["include_screenshot"], true);
        assert_eq!(w_args["include_accessibility_tree"], true);
        cua_driver_contract::validate_success_output(
            "click",
            verified.structured_content.clone().unwrap(),
        )
        .expect("ActionResult structuredContent remains strictly conforming");
        assert!(verified
            .content
            .iter()
            .any(|c| matches!(c, Content::Image { .. })));
        assert!(verified.content.iter().any(
            |c| matches!(c, Content::Text { text, .. } if text.contains("[s00000001:0] button \"OK\""))
        ));

        // 3. Desktop scope with screenshot_after routes to get_desktop_state.
        let desk = wire
            .invoke(
                "click",
                json!({
                    "scope": "desktop",
                    "x": 10,
                    "y": 20,
                    "screenshot_after": true
                }),
            )
            .await;
        assert_ne!(desk.is_error, Some(true));
        assert_eq!(desk_calls.lock().unwrap().len(), 1);
        assert!(desk
            .content
            .iter()
            .any(|c| matches!(c, Content::Image { .. })));

        // 4. Failed/refused action never triggers post-action observation.
        let failed = wire
            .invoke(
                "click",
                json!({
                    "pid": 42,
                    "window_id": 7,
                    "x": 10,
                    "y": 20,
                    "fail": true,
                    "screenshot_after": true,
                    "include_tree": true
                }),
            )
            .await;
        assert_eq!(failed.is_error, Some(true));
        assert_eq!(win_calls.lock().unwrap().len(), 1);
    }
}
