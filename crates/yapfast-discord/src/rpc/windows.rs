//! Windows Discord RPC Named Pipe server.
//!
//! Listens on `\\.\pipe\discord-ipc-0` through `\\.\pipe\discord-ipc-9`.
//! Safe against official Discord client: never hijacks, terminates, or interferes
//! with existing named pipes.

use std::{collections::HashSet, sync::Arc, time::Duration};

use anyhow::{Result, bail};
use serde_json::Value;
use tokio::{
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
    sync::{mpsc, watch},
    task::JoinSet,
};

use crate::{
    api::Api,
    rpc::proto::{self, MAX_CLIENTS},
    service::Snapshot,
};

fn pipe_options(first: bool) -> ServerOptions {
    let mut options = ServerOptions::new();
    // Each connected client keeps an instance while one more listens.
    options
        .first_pipe_instance(first)
        .max_instances(MAX_CLIENTS + 1)
        .reject_remote_clients(true);
    options
}

mod security {
    use std::ffi::c_void;

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    const SDDL_REVISION_1: u32 = 1;

    #[repr(C)]
    pub(super) struct SecurityAttributes {
        pub n_length: u32,
        pub lp_security_descriptor: *mut c_void,
        pub b_inherit_handle: i32,
    }

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    #[repr(C)]
    struct TokenUser {
        user: SidAndAttributes,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn LocalFree(hmem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: *mut c_void,
            token_information_class: u32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: *const u16,
            string_sd_revision: u32,
            security_descriptor: *mut *mut c_void,
            security_descriptor_size: *mut u32,
        ) -> i32;
    }

    struct HandleGuard(*mut c_void);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is an open Win32 token handle owned by this guard.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    struct LocalMemGuard(*mut c_void);

    impl Drop for LocalMemGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `ConvertSidToStringSidW` or
                // `ConvertStringSecurityDescriptorToSecurityDescriptorW` and must be freed via `LocalFree`.
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    pub(super) struct PipeSecurity {
        _sd: LocalMemGuard,
        attrs: SecurityAttributes,
    }

    impl PipeSecurity {
        /// Builds a `SECURITY_ATTRIBUTES` restricting the pipe DACL solely to
        /// the current user's SID and requiring Medium Integrity or higher.
        pub(super) fn current_user() -> std::io::Result<Self> {
            let sid = current_user_sid()?;
            let sddl = format!("D:P(A;;GA;;;{sid})S:(ML;;NW;;;ME)\0");
            let wide: Vec<u16> = sddl.encode_utf16().collect();
            let mut sd: *mut c_void = std::ptr::null_mut();
            // SAFETY: `wide` is NUL-terminated UTF-16 and `sd` receives a LocalAlloc descriptor.
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || sd.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self {
                _sd: LocalMemGuard(sd),
                attrs: SecurityAttributes {
                    n_length: std::mem::size_of::<SecurityAttributes>() as u32,
                    lp_security_descriptor: sd,
                    b_inherit_handle: 0,
                },
            })
        }

        pub(super) fn as_mut_ptr(&mut self) -> *mut c_void {
            std::ptr::from_mut(&mut self.attrs).cast()
        }
    }

    fn current_user_sid() -> std::io::Result<String> {
        let mut token: *mut c_void = std::ptr::null_mut();
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for `OpenProcessToken`.
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if ok == 0 || token.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let _token_guard = HandleGuard(token);

        let mut needed: u32 = 0;
        // SAFETY: First call queries required buffer size for `TokenUser`.
        unsafe {
            GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
        }
        if needed == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Align buffer to pointer size for `TokenUser`.
        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buf = vec![0usize; words];
        // SAFETY: `buf` is pointer-aligned and has at least `needed` bytes.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `GetTokenInformation(TokenUser)` wrote a valid `TokenUser` struct at start of `buf`.
        let sid_ptr = unsafe { (*buf.as_ptr().cast::<TokenUser>()).user.sid };
        let mut wide_sid: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sid_ptr` points to the SID inside `buf`; `wide_sid` is freed via `LocalMemGuard`.
        let ok = unsafe { ConvertSidToStringSidW(sid_ptr, &mut wide_sid) };
        if ok == 0 || wide_sid.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let _sid_guard = LocalMemGuard(wide_sid.cast());
        let mut len = 0usize;
        // SAFETY: `ConvertSidToStringSidW` returns a NUL-terminated UTF-16 string.
        unsafe {
            while *wide_sid.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(wide_sid, len);
            Ok(String::from_utf16_lossy(slice))
        }
    }
}

fn create_pipe_instance(first: bool, pipe_name: &str) -> std::io::Result<NamedPipeServer> {
    let mut sec = security::PipeSecurity::current_user()?;
    // SAFETY: `sec.as_mut_ptr()` points to a valid `SECURITY_ATTRIBUTES` whose security descriptor
    // stays alive for the duration of `create_with_security_attributes_raw`.
    unsafe { pipe_options(first).create_with_security_attributes_raw(pipe_name, sec.as_mut_ptr()) }
}

/// Selects a free named pipe slot from 0 to 9 without interfering with
/// existing servers (such as the official Discord client).
fn select_pipe_slot(prefix: &str) -> Result<(String, NamedPipeServer)> {
    for slot in 0..10 {
        let pipe_name = format!(r"\\.\pipe\{prefix}-{slot}");
        // first_pipe_instance(true) ensures that if another process (like official Discord)
        // has already created this pipe, Windows rejects the call with an error.
        // We do not hijack or replace it; we gracefully proceed to the next slot.
        let server = match create_pipe_instance(true, &pipe_name) {
            Ok(s) => s,
            Err(_) => continue,
        };
        return Ok((pipe_name, server));
    }
    bail!("no free Discord IPC pipe in slots 0..9")
}

/// Runs the Windows Named Pipe server and manages connected clients.
async fn serve_windows(
    pipe_name: &str,
    initial_server: NamedPipeServer,
    api: Arc<Api>,
    snapshots: watch::Receiver<Arc<Snapshot>>,
    activity: &watch::Sender<Option<Arc<Value>>>,
) {
    let (updates, mut incoming) = mpsc::channel(MAX_CLIENTS);
    let mut clients = JoinSet::new();
    let mut connected = HashSet::new();
    let mut next = 0_u64;
    let mut active = Vec::<(u64, Arc<Value>)>::new();
    let mut disabled = crate::game_detection::custom_games::subscribe_disabled();
    let mut current_server = initial_server;

    loop {
        let removed = tokio::select! {
            biased;
            () = activity.closed() => break,
            connected_client = current_server.connect(), if clients.len() < MAX_CLIENTS => {
                if connected_client.is_ok() {
                    // Client connected. Create next pipe instance to accept subsequent clients.
                    let next_server = match create_pipe_instance(false, pipe_name) {
                        Ok(s) => s,
                        Err(error) => {
                            tracing::warn!(%error, "could not create next named pipe instance");
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            continue;
                        }
                    };
                    let stream = std::mem::replace(&mut current_server, next_server);
                    next += 1;
                    let id = next;
                    connected.insert(id);
                    let api = api.clone();
                    let snapshots = snapshots.clone();
                    let updates = updates.clone();
                    clients.spawn(async move {
                        if let Err(error) = proto::connection(stream, api, snapshots, updates, id).await {
                            tracing::debug!(%error, "Windows Discord RPC client ended");
                        }
                        id
                    });
                }
                None
            }
            Some((id, value, artwork_only)) = incoming.recv() => {
                if !connected.contains(&id) {
                    continue;
                }
                if artwork_only {
                    if let Some((_, shown)) = active.iter_mut().find(|(other, _)| *other == id)
                        && let Some(value) = value
                    {
                        *shown = value;
                    }
                } else {
                    active.retain(|(other, _)| *other != id);
                    if let Some(value) = value {
                        active.push((id, value));
                    }
                }
                None
            }
            Some(done) = clients.join_next(), if !clients.is_empty() => done.ok(),
            _ = disabled.changed() => None,
        };

        if let Some(id) = removed {
            connected.remove(&id);
            active.retain(|(other, _)| *other != id);
        }

        activity.send_if_modified(|shown| {
            let disabled = disabled.borrow_and_update();
            let next = active.iter().rev().find_map(|(_, value)| {
                let name = value["name"].as_str()?;
                (!crate::game_detection::custom_games::is_disabled(&disabled, name))
                    .then_some(value)
            });
            if shown.as_ref() == next {
                false
            } else {
                *shown = next.cloned();
                true
            }
        });
    }
}

/// Spawns the Windows Named Pipe Discord RPC receiver.
pub(crate) fn start(
    api: Arc<Api>,
    snapshots: watch::Receiver<Arc<Snapshot>>,
) -> watch::Receiver<Option<Arc<Value>>> {
    let (activity, receiver) = watch::channel(None);
    tokio::spawn(async move {
        let disabled = std::env::var_os("YAPFAST_DISCORD_RPC").is_some_and(|v| v == "0");
        let prefix = if crate::client::test_server().is_some() {
            std::env::var_os("YAPFAST_DISCORD_RPC_DIR").and_then(|path| {
                std::path::Path::new(&path)
                    .file_name()?
                    .to_str()
                    .map(str::to_owned)
            })
        } else {
            Some("discord-ipc".to_owned())
        };
        if !disabled && let Some(prefix) = prefix {
            match select_pipe_slot(&prefix) {
                Ok((pipe_name, server)) => {
                    tracing::info!("Windows Discord RPC listening on named pipe");
                    serve_windows(&pipe_name, server, api, snapshots, &activity).await;
                    activity.send_replace(None);
                    return;
                }
                Err(error) => tracing::warn!(%error, "Windows Discord RPC named pipe unavailable"),
            }
        }
        activity.closed().await;
    });
    receiver
}

#[cfg(test)]
mod tests {
    use tokio::net::windows::named_pipe::ClientOptions;

    use super::*;

    #[tokio::test]
    async fn sddl_restricted_pipe_accepts_same_user_client() {
        let pipe_name = format!(r"\\.\pipe\yapfast-rpc-sec-test-{}", std::process::id());
        let server = create_pipe_instance(true, &pipe_name).expect("create secured pipe");
        let accept = tokio::spawn(async move { server.connect().await });
        let _client = ClientOptions::new()
            .open(&pipe_name)
            .expect("same-user client should connect to SDDL-restricted pipe");
        accept.await.unwrap().expect("server accept");
    }
}
