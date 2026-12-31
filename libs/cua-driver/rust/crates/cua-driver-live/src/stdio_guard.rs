// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Isolate the MCP / private-worker JSON-RPC `stdout` stream from accidental
//! non-JSON process output.
//!
//! When Cua Driver runs as an MCP server or private SDK worker over stdio,
//! file descriptor 1 (`STDOUT_FILENO`) is initially the JSON-RPC frame pipe.
//! Native desktop libraries (Xlib, GLib, PipeWire, Mesa, portal helpers) or
//! inherited child descriptors writing a diagnostic line to `stdout` corrupt
//! strict JSON-RPC callers with `JSONDecodeError`.
//!
//! [`isolate_protocol_stdout`] duplicates the original `stdout` descriptor
//! with `FD_CLOEXEC` for exclusive use by the JSON-RPC writer and redirects
//! `STDOUT_FILENO` to `STDERR_FILENO` so all incidental writes route strictly
//! to `stderr`.

use std::io::{self, Write};
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};
use std::task::{Context, Poll};
use tokio::io::AsyncWrite;

#[cfg(unix)]
static PROTOCOL_STDOUT: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();

/// Claim the process's original `stdout` for JSON-RPC framing and redirect
/// `STDOUT_FILENO` to `STDERR_FILENO`. Idempotent within a process.
pub fn isolate_protocol_stdout() -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        extern "C" {
            fn dup2(src: std::ffi::c_int, dst: std::ffi::c_int) -> std::ffi::c_int;
        }
        let slot = PROTOCOL_STDOUT.get_or_init(|| Mutex::new(None));
        let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_some() {
            return Ok(());
        }
        // `try_clone_to_owned` duplicates stdout with `FD_CLOEXEC` so child
        // processes never inherit an open write handle to the JSON-RPC pipe.
        let owned = io::stdout().as_fd().try_clone_to_owned()?;
        let file = std::fs::File::from(owned);
        if unsafe { dup2(2, 1) } < 0 {
            return Err(io::Error::last_os_error());
        }
        *guard = Some(file);
    }
    Ok(())
}

/// Synchronous writer bound to the isolated JSON-RPC protocol `stdout`.
pub enum ProtocolStdout {
    #[cfg(unix)]
    File(std::fs::File),
    Std(io::Stdout),
}

impl Write for ProtocolStdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::File(file) => file.write(buf),
            Self::Std(out) => out.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::File(file) => file.flush(),
            Self::Std(out) => out.flush(),
        }
    }
}

/// Asynchronous writer bound to the isolated JSON-RPC protocol `stdout`.
pub enum AsyncProtocolStdout {
    #[cfg(unix)]
    File(tokio::fs::File),
    Std(tokio::io::Stdout),
}

impl AsyncWrite for AsyncProtocolStdout {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::File(file) => Pin::new(file).poll_write(cx, buf),
            Self::Std(out) => Pin::new(out).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::File(file) => Pin::new(file).poll_flush(cx),
            Self::Std(out) => Pin::new(out).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::File(file) => Pin::new(file).poll_shutdown(cx),
            Self::Std(out) => Pin::new(out).poll_shutdown(cx),
        }
    }
}

/// Obtain a synchronous writer to the isolated JSON-RPC `stdout` stream.
pub fn protocol_stdout() -> io::Result<ProtocolStdout> {
    isolate_protocol_stdout()?;
    #[cfg(unix)]
    if let Some(slot) = PROTOCOL_STDOUT.get() {
        let guard = slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(file) = guard.as_ref() {
            return Ok(ProtocolStdout::File(file.try_clone()?));
        }
    }
    Ok(ProtocolStdout::Std(io::stdout()))
}

/// Obtain an asynchronous writer to the isolated JSON-RPC `stdout` stream.
pub fn async_protocol_stdout() -> io::Result<AsyncProtocolStdout> {
    #[cfg(unix)]
    {
        if let ProtocolStdout::File(file) = protocol_stdout()? {
            return Ok(AsyncProtocolStdout::File(tokio::fs::File::from_std(file)));
        }
    }
    Ok(AsyncProtocolStdout::Std(tokio::io::stdout()))
}
