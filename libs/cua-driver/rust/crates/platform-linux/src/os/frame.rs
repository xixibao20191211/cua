// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Move and size a window through the X11 window manager or verified Wayland
//! compositor helper.

use super::observe::Window;
use crate::{
    wayland::{self, shell_helper::WindowFrameFailure},
    x11,
};
use cua_driver_core::{
    desktop_state::{desktop, foreground::operation_deadline},
    os::{whole_pixels, FrameReadback, Rect, Refusal, RefusalCode},
};
use std::time::Duration;

/// How long the window manager may take to apply the frame, and the gap
/// between two reads while no event reports a move.
const SETTLE: Duration = Duration::from_millis(320);
const READ_GAP: Duration = Duration::from_millis(40);

fn map_wayland_frame_failure(pid: u32, id: u64, failure: WindowFrameFailure) -> Refusal {
    match failure {
        WindowFrameFailure::HelperUnavailable => Refusal::new(
            RefusalCode::OperationFailed,
            "Wayland set_window_frame requires the GNOME Shell WinRects helper (API 15 or newer)",
        )
        .reason("not_supported"),
        WindowFrameFailure::HelperTooOld { api } => {
            let found = api.map_or_else(|| "unknown".to_owned(), |v| v.to_string());
            Refusal::new(
                RefusalCode::OperationFailed,
                format!(
                    "GNOME Shell WinRects helper API {found} does not support MoveResize \
                     (requires API 15; reinstall wayland-helper with --force and re-login)"
                ),
            )
            .reason("not_supported")
        }
        WindowFrameFailure::InvalidArguments(detail) => {
            Refusal::new(RefusalCode::InvalidArguments, detail)
        }
        WindowFrameFailure::WindowNotFound => Refusal::new(
            RefusalCode::WindowNotFound,
            format!("window {id} was not found for pid {pid}"),
        ),
        WindowFrameFailure::WindowPidMismatch { actual } => Refusal::new(
            RefusalCode::WindowPidMismatch,
            format!("window {id} belongs to pid {actual}, not pid {pid}"),
        ),
        WindowFrameFailure::Failed(detail) => {
            Refusal::failed(detail).reason("set_window_frame_failed")
        }
    }
}

pub(crate) fn set(window: &Window, to: Rect) -> Result<FrameReadback, Refusal> {
    let to = whole_pixels(to)?;
    let target = window.target();
    let (pid, id) = (target.pid.0, target.window.0);
    let on_wayland = wayland::is_wayland();
    let read = || {
        let windows = if on_wayland {
            wayland::shell_helper::list_windows(Some(pid)).unwrap_or_default()
        } else {
            x11::list_windows(Some(pid))
        };
        let seen = windows.into_iter().find(|window| window.xid == id)?;
        Some([
            f64::from(seen.x),
            f64::from(seen.y),
            f64::from(seen.width),
            f64::from(seen.height),
        ])
    };
    let before = read();
    let lost = if on_wayland {
        wayland::shell_helper::request_window_frame(id, pid, to)
            .map_err(|failure| map_wayland_frame_failure(pid, id, failure))?
    } else {
        x11::request_window_frame(id, pid, to)
            .map_err(|error| Refusal::failed(error.to_string()).reason("set_window_frame_failed"))?
    };
    let requested = to.map(f64::from);
    let mut after = None;
    if lost.is_some() {
        after = read();
    } else {
        desktop().await_fact(operation_deadline(SETTLE), READ_GAP, READ_GAP, || {
            after = read().or(after);
            (after == Some(requested)).then_some(())
        });
    }
    Ok(FrameReadback {
        requested,
        before,
        after,
        tolerance: 0.0,
        errors: lost.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::protocol::ToolResult;

    #[test]
    fn maps_wayland_frame_failures_to_structured_refusals() {
        let unavailable: ToolResult =
            map_wayland_frame_failure(42, 7, WindowFrameFailure::HelperUnavailable).into();
        let fields = unavailable.structured_content.unwrap();
        assert_eq!(fields["code"], "operation_failed");
        assert_eq!(fields["reason"], "not_supported");

        let outdated: ToolResult =
            map_wayland_frame_failure(42, 7, WindowFrameFailure::HelperTooOld { api: Some(14) })
                .into();
        let fields = outdated.structured_content.unwrap();
        assert_eq!(fields["code"], "operation_failed");
        assert_eq!(fields["reason"], "not_supported");
        assert!(fields["refusal"]["message"]
            .as_str()
            .unwrap()
            .contains("API 14"));

        let missing: ToolResult =
            map_wayland_frame_failure(42, 7, WindowFrameFailure::WindowNotFound).into();
        assert_eq!(
            missing.structured_content.unwrap()["code"],
            "window_not_found"
        );

        let mismatch: ToolResult =
            map_wayland_frame_failure(42, 7, WindowFrameFailure::WindowPidMismatch { actual: 99 })
                .into();
        assert_eq!(
            mismatch.structured_content.unwrap()["code"],
            "window_pid_mismatch"
        );

        let invalid: ToolResult = map_wayland_frame_failure(
            42,
            7,
            WindowFrameFailure::InvalidArguments("bad size".into()),
        )
        .into();
        assert_eq!(
            invalid.structured_content.unwrap()["code"],
            "invalid_arguments"
        );
    }
}
