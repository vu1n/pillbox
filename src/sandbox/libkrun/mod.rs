//! Local microVM backend (libkrun) — **feature-gated** (`libkrun`); Linux/KVM + macOS/HVF.
//!
//! The graduation of the `libkrun-boot` proof crate into a real [`SandboxBackend`]
//! (feature-gated).
//! [`LibkrunBackend::run`] boots a microVM and runs the agent end-to-end: a
//! CoW-cloned + secret-scrubbed workspace and the agent's auth home; the agent
//! under an in-guest `pillbox pty-host` serving the `Frame` protocol over vsock
//! (the parent attaches + pumps the terminal); a userspace egress stack in the
//! VMM child ([`egress`]) — virtio-net + smoltcp with a default-deny DNS fence;
//! an owned TLS MITM ([`vault`]) that terminates the allowlisted providers,
//! **swaps a stubbed credential for the real one** (the env-fork — the real never
//! enters the VM; see the guard in `run`), and forwards to the real upstream; and
//! §0 transcript events tailed into the `SessionLog`. Design + the deferred
//! consolidation items: `docs/libkrun-sandbox.md` (L1–L5).
//!
//! **Subprocess VMM (the load-bearing shape).** `krun_start_enter` does *not*
//! return — the VMM takes over the calling process and `exit()`s with the
//! guest's code when the VM shuts down. A `SandboxBackend::run` that called it
//! in-process would terminate the whole pillbox CLI (no cleanup, no attach
//! supervision, no `Ok`). So the backend **re-execs itself** as a hidden
//! `__krun-vmm` child that *becomes* the VM, while the parent supervises it
//! (and, in later slices, connects to the control sockets the child sets up for
//! attach + §0). The child's process exit code IS the guest's exit code.
//!
//! Build + run (macOS/HVF; on Linux/KVM drop the codesign step — KVM needs no entitlement):
//! ```text
//! cargo build --features libkrun
//! codesign --entitlements krun/entitlements.plist -f -s - target/debug/pillbox
//! PILLBOX_BACKEND=libkrun pillbox run --agent claude
//! ```
//! Re-codesign after every build (cargo invalidates the signature). Select at
//! runtime with `PILLBOX_BACKEND=libkrun`.
// libkrun is the local backend and the default build.

use std::ffi::CString;
use std::os::raw::{c_char, c_int};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

mod boot;
mod egress;
mod host;
mod http;
mod jit_refresh;
mod local_forward;
pub(crate) mod login;
mod metadata;
mod mitm;
pub(crate) mod repository;
mod rootfs;
mod rootfs_backing;
pub(crate) mod sandbox_vm;
mod session;
pub(crate) mod text_harness;
mod vault;

// Host-capability probes the launch preflight shares with `doctor`.
use host::{disk_headroom, runtime_deps_present, MIN_HEADROOM_BYTES};

use crate::agents::AgentSpec;
use crate::errors::PillboxError;
use crate::pillbox::Pillbox;
use crate::sandbox::oci;
use crate::workspace::cow::{cow_clone_dir, CloneMethod};
use egress::EgressSpec;

/// libkrun C API bindings — the single home for the `unsafe extern "C"`
/// signatures (header: `/opt/homebrew/include/libkrun.h`; linked + rpath'd by
/// `build.rs` under the `libkrun` feature). `krun_add_vsock_port` (attach, L4)
/// and `krun_add_net_unixstream` (egress, L5) are declared ahead of the slices
/// that consume them — the same contract-first stance as `contract.rs`.
#[allow(dead_code)]
pub(crate) mod ffi {
    use std::os::raw::{c_char, c_int};

    #[link(name = "krun")]
    extern "C" {
        pub fn krun_create_ctx() -> c_int;
        pub fn krun_set_vm_config(ctx_id: u32, num_vcpus: u8, ram_mib: u32) -> c_int;
        pub fn krun_set_root(ctx_id: u32, root_path: *const c_char) -> c_int;
        pub fn krun_set_workdir(ctx_id: u32, workdir: *const c_char) -> c_int;
        pub fn krun_add_vsock_port(ctx_id: u32, port: u32, c_filepath: *const c_char) -> c_int;
        /// `listen=false`: guest dials `port`, libkrun bridges to the host unix
        /// socket (host listens) — the foreground attach. `listen=true`: the guest
        /// listens on `port`, libkrun binds the host unix socket (a host client
        /// dials it) — the **detach** direction, so the socket persists for reattach
        /// after the parent returns.
        pub fn krun_add_vsock_port2(
            ctx_id: u32,
            port: u32,
            c_filepath: *const c_char,
            listen: bool,
        ) -> c_int;
        pub fn krun_add_net_unixstream(
            ctx_id: u32,
            c_path: *const c_char,
            fd: c_int,
            c_mac: *const u8,
            features: u32,
            flags: u32,
        ) -> c_int;
        pub fn krun_add_virtiofs(ctx_id: u32, c_tag: *const c_char, c_path: *const c_char)
            -> c_int;
        pub fn krun_disable_implicit_vsock(ctx_id: u32) -> c_int;
        pub fn krun_add_vsock(ctx_id: u32, tsi_features: u32) -> c_int;
        pub fn krun_set_exec(
            ctx_id: u32,
            exec_path: *const c_char,
            argv: *const *const c_char,
            envp: *const *const c_char,
        ) -> c_int;
        pub fn krun_start_enter(ctx_id: u32) -> c_int;
    }
}

/// The microVM spec the parent hands the VMM child (via a temp file — paths,
/// not secrets). The guest env (incl. any `--with` secrets) travels separately
/// as the child process's *environment*, which the child forwards to the guest
/// — never on argv or in this file.
#[derive(Serialize, Deserialize)]
struct VmSpec {
    rootfs: String,
    vcpus: u8,
    ram_mib: u32,
    /// virtio-fs shares: host dir → guest tag (mounted by the exec script).
    shares: Vec<Share>,
    /// Guest entrypoint argv (`exec[0]` is the path).
    exec: Vec<String>,
    /// vsock channels, each a guest port bridged to a host unix socket (attach,
    /// HTTP forward, exec, OAuth callback relay…). Every entry is registered with
    /// libkrun, and a self-destructing [`CommitGuard`] scrubs every `host_sock`.
    #[serde(default)]
    vsock: Vec<VsockAttach>,
    /// Egress: when set, the child attaches a virtio-net device and runs the
    /// userspace stack (DNS fence over `allowlist`). Policy only — non-secret.
    egress: Option<EgressSpec>,
    /// One-shot VMMs retain owner liveness; bounded invocations also have a deadline.
    #[serde(default)]
    ownership: Option<repository::OwnershipSpec>,
    /// No network: disable libkrun's implicit TSI, which it otherwise turns on
    /// whenever no virtio-net device is attached. Set for an offline grader.
    #[serde(default)]
    offline: bool,
}

/// Serde form of the broker-JIT context handed to the VMM child in the spec file
/// (paths/ids only — never a secret; the child reads the real token host-side from
/// `creds_path` and it stays in the child's memory + the MITM swap). Converted to
/// [`jit_refresh::RefreshCtx`] in the child.
#[derive(Serialize, Deserialize, Clone)]
struct RefreshSpec {
    /// The LIVE host creds file (not the stubbed guest clone) the child rotates + reads
    /// the fresh token back from, coordinated via the shared `TokenStore`.
    creds_path: String,
    auth_id: String,
    /// The public access-token stub identifying which swap pair to keep fresh.
    access_stub: String,
}

#[derive(Serialize, Deserialize)]
struct Share {
    tag: String,
    host_path: String,
}

/// A stub→real credential substitution the MITM applies to the guest→upstream
/// stream. Passed parent→child on **stdin** (out-of-band): the real value never
/// touches the guest env, argv, or the VmSpec file.
#[derive(Serialize, Deserialize)]
struct SwapPair {
    stub: String,
    real: String,
    /// Hosts this credential is bound to — the MITM applies the swap ONLY on a
    /// connection whose pinned SNI is in this set, so a stub leaked into the guest
    /// can't be replayed to a *different* allowlisted host to extract the real
    /// (destination-bound release). OAuth → the provider's intercept set; a
    /// vaulted `--with` → its declared `vault.host`.
    #[serde(default)]
    hosts: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct VsockAttach {
    port: u32,
    host_sock: String,
    /// `false`: guest dials the host (foreground — parent binds + accepts).
    /// `true`: guest listens, libkrun binds `host_sock` (detach — it persists for
    /// reattach after the parent returns). Selects `krun_add_vsock_port{,2}`.
    #[serde(default)]
    listen: bool,
}

/// The local microVM backend: the default substrate (`PILLBOX_BACKEND` unset or
/// `libkrun`) on a build with the `libkrun` feature.
///
/// Shares the agent's auth home, CoW-clones + secret-scrubs the workspace,
/// composes the run env, launches the agent under an in-guest pty-host serving the `Frame`
/// protocol over vsock (L4), and attaches a userspace egress stack with a DNS
/// fence (L5a). The vault-v2 MITM (terminate + cred swap + forward) and §0 are
/// the remaining slices — L5b consumes the DNS-pin this egress stack populates.
pub(crate) struct LibkrunBackend;

/// Where the guest writes the vault CA cert (system trust dir → `update-ca-certificates`;
/// also `NODE_EXTRA_CA_CERTS` for Node agents). The cert is public — the key never leaves the host.
const GUEST_CA_PATH: &str = "/usr/local/share/ca-certificates/pillbox-vault.crt";

/// The libkrun backend's internal re-exec entrypoints, dispatched on argv[1]
/// before the CLI parses; returns only when argv names neither. Not user-facing
/// commands: the backend sets their argv.
///
/// - `__krun-vmm`: the VMM child *becomes* the microVM. `krun_start_enter`
///   doesn't return — it `exit()`s with the guest's code when the VM shuts down —
///   so the backend spawns this hidden subprocess and supervises it from the
///   parent (which keeps a live process for attach + cleanup).
/// - `__repository-image`: the image-preparation guardian.
pub(crate) fn child_main() {
    match std::env::args().nth(1).as_deref() {
        Some("__krun-vmm") => vmm_child_main(),
        Some("__repository-image") => repository::image_child_main(),
        _ => {}
    }
}

/// The VMM child (`pillbox __krun-vmm <spec.json>`). Reads the [`VmSpec`],
/// configures a libkrun context (root + virtio-fs shares + exec), and enters it.
///
/// **This process's environment is forwarded to `krun_set_exec`** — and libkrun
/// serializes exec env + argv into the kernel cmdline, which accepts printable
/// ASCII only. So the parent spawns this child with `env_clear()` + the static
/// base env only; the composed guest env (and the agent argv's prompt) travel in
/// the boot script instead (see `boot::boot_channel`). `krun_start_enter`
/// does not return — it `exit()`s with the guest's code; only returns on a
/// pre-boot config error.
pub(crate) fn vmm_child_main() -> ! {
    let spec_path = match std::env::args().nth(2) {
        Some(p) => p,
        None => {
            eprintln!("krun-vmm: usage: pillbox __krun-vmm <spec.json>");
            std::process::exit(2);
        }
    };
    let raw = match std::fs::read_to_string(&spec_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("krun-vmm: read spec {spec_path}: {e}");
            std::process::exit(2);
        }
    };
    let mut spec: VmSpec = match serde_json::from_str(&raw) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("krun-vmm: parse spec {spec_path}: {e}");
            std::process::exit(2);
        }
    };
    if spec.exec.is_empty() {
        eprintln!("krun-vmm: spec.exec is empty");
        std::process::exit(2);
    }
    if let Some(ownership) = &spec.ownership {
        if let Err(error) = repository::arm_vmm_ownership(ownership) {
            eprintln!("krun-vmm: cannot establish invocation ownership: {error:#}");
            std::process::exit(2);
        }
    }

    // Self-destruct guard (detached/server launches only). A reparented VMM
    // outlives its launcher by design — but if the launcher is killed BEFORE it
    // commits the session record (e.g. an eval watchdog `kill -9`s a slow `run`),
    // nothing ever ties this VM to a session, so neither it nor `session rm` can
    // reap it: an orphan. The guard watches for the launcher's death before the
    // record appears and tears this VM down itself. Read (and CLEAR) it before the
    // env is forwarded to the guest below, so the coordination vars don't leak in.
    let commit_guard = CommitGuard::from_env(&spec, &spec_path);

    // Keep every CString alive until after start_enter.
    let rootfs = cstr(&spec.rootfs);
    let workdir = cstr("/");
    let exec = cstr(&spec.exec[0]);
    let arg_cstrs: Vec<CString> = spec.exec[1..].iter().map(|s| cstr(s)).collect();
    let mut argv_ptrs: Vec<*const c_char> = arg_cstrs.iter().map(|c| c.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    // Forward this process's env (= the guest env; see the doc above) to the VM.
    let env_cstrs: Vec<CString> = std::env::vars()
        .map(|(k, v)| cstr(&format!("{k}={v}")))
        .collect();
    let mut envp: Vec<*const c_char> = env_cstrs.iter().map(|c| c.as_ptr()).collect();
    envp.push(std::ptr::null());
    let shares: Vec<(CString, CString)> = spec
        .shares
        .iter()
        .map(|s| (cstr(&s.tag), cstr(&s.host_path)))
        .collect();
    let vsock: Vec<(u32, CString, bool)> = spec
        .vsock
        .iter()
        .map(|v| (v.port, cstr(&v.host_sock), v.listen))
        .collect();
    // Egress: a passt socketpair — one end to libkrun's virtio-net, the other to
    // our userspace stack (which the child runs in a thread beside the VM).
    let net: Option<(c_int, c_int, EgressSpec)> = spec.egress.take().map(|e| {
        let mut fds = [0 as c_int; 2];
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) } != 0 {
            eprintln!(
                "krun-vmm: egress socketpair: {}",
                std::io::Error::last_os_error()
            );
            std::process::exit(1);
        }
        (fds[0], fds[1], e)
    });
    // Read the stub→real credential pairs the parent pipes on stdin (the env-fork
    // channel — reals arrive out-of-band, never in the guest env/argv/VmSpec).
    let swap_pairs = if net.is_some() {
        read_swap_pairs()
    } else {
        Vec::new()
    };

    unsafe {
        let ctx = ffi::krun_create_ctx();
        if ctx < 0 {
            eprintln!("krun-vmm: krun_create_ctx rc={ctx}");
            std::process::exit(1);
        }
        let ctx = ctx as u32;
        let mut rc = ffi::krun_set_vm_config(ctx, spec.vcpus, spec.ram_mib);
        if spec.offline
            || spec
                .ownership
                .as_ref()
                .is_some_and(repository::OwnershipSpec::is_bounded)
        {
            // Omitting virtio-net otherwise enables implicit TSI in libkrun.
            rc = rc.min(ffi::krun_disable_implicit_vsock(ctx));
            rc = rc.min(ffi::krun_add_vsock(ctx, 0));
        }
        rc = rc.min(ffi::krun_set_root(ctx, rootfs.as_ptr()));
        rc = rc.min(ffi::krun_set_workdir(ctx, workdir.as_ptr()));
        for (tag, host) in &shares {
            rc = rc.min(ffi::krun_add_virtiofs(ctx, tag.as_ptr(), host.as_ptr()));
        }
        for (port, host_sock, listen) in &vsock {
            // Foreground (listen=false): the guest pty-host dials `port`, libkrun
            // bridges to the parent's pre-bound listener at `host_sock` — no race
            // (the parent's accept waits for us). Detach (listen=true): the guest
            // listens, libkrun binds `host_sock` so it persists for reattach after
            // the parent returns.
            rc = rc.min(if *listen {
                ffi::krun_add_vsock_port2(ctx, *port, host_sock.as_ptr(), true)
            } else {
                ffi::krun_add_vsock_port(ctx, *port, host_sock.as_ptr())
            });
        }
        if let Some((libkrun_fd, _, _)) = net.as_ref() {
            rc = rc.min(ffi::krun_add_net_unixstream(
                ctx,
                std::ptr::null(),
                *libkrun_fd,
                egress::GUEST_MAC.as_ptr(),
                0,
                0,
            ));
        }
        rc = rc.min(ffi::krun_set_exec(
            ctx,
            exec.as_ptr(),
            argv_ptrs.as_ptr(),
            envp.as_ptr(),
        ));
        if rc < 0 {
            eprintln!("krun-vmm: configuration failed (rc={rc})");
            std::process::exit(1);
        }
        // Run the userspace egress stack on our end of the socketpair before the
        // VM boots, so it's servicing frames the moment the guest's NIC comes up.
        // The thread dies when start_enter exit()s this process on VM shutdown.
        if let Some((_, host_fd, egress)) = net {
            std::thread::spawn(move || egress::run(host_fd, egress, swap_pairs));
        }
        // Arm the self-destruct watcher just before boot: it self-destructs an
        // abandoned launch (launcher gone before the record commits). On commit it
        // returns and the VM lives on independently (reaped later by `session rm`).
        if let Some(guard) = commit_guard {
            std::thread::spawn(move || guard.watch());
        }
        let rc = ffi::krun_start_enter(ctx);
        eprintln!("krun-vmm: start_enter returned {rc} (pre-boot config error)");
        std::process::exit(1);
    }
}

/// The host-only env a reparented VMM's [`CommitGuard`] is armed with: set by
/// `session::arm_commit_guard`, read and cleared by [`CommitGuard::from_env`].
pub(super) const COMMIT_OWNER_PID: &str = "PILLBOX_COMMIT_OWNER_PID";
pub(super) const COMMIT_RECORD: &str = "PILLBOX_COMMIT_RECORD";
pub(super) const COMMIT_DEADLINE: &str = "PILLBOX_COMMIT_DEADLINE";
/// The host home: the VMM's own `HOME` is the guest's.
pub(super) const COMMIT_HOME: &str = "PILLBOX_COMMIT_HOME";

/// One of three states the [`CommitGuard`] watcher resolves each poll. Split out as
/// a pure function so the (otherwise process-killing) decision is unit-testable.
#[derive(Debug, PartialEq, Eq)]
enum CommitState {
    /// Record not yet written, launcher still alive, deadline not reached — keep waiting.
    Pending,
    /// The session record exists: the launch committed. Stop watching; the VM is now
    /// independent and teardown belongs to `session rm`.
    Committed,
    /// No record AND (launcher dead OR deadline passed): the launch was abandoned —
    /// self-destruct so this reparented VM can't orphan.
    Abandoned,
}

/// Pure watcher decision. `record_exists` is the commit signal (host wrote the
/// session record). The deadline is a backstop for an owner pid that was recycled
/// or hung (so a launch that never commits can't wait forever).
fn commit_state(record_exists: bool, owner_alive: bool, past_deadline: bool) -> CommitState {
    if record_exists {
        CommitState::Committed
    } else if !owner_alive || past_deadline {
        CommitState::Abandoned
    } else {
        CommitState::Pending
    }
}

/// Self-destruct guard for a detached/server VMM. Handed to the VMM child via the
/// `PILLBOX_COMMIT_*` env (a host-only coordination channel, cleared before the
/// guest env is composed). See the call site in [`vmm_child_main`].
struct CommitGuard {
    /// The launching CLI's pid. The launch is "in progress" while it's alive.
    owner_pid: i32,
    /// The session record file the host writes on commit — its EXISTENCE is the
    /// commit signal ("record exists ⟺ committed", exact, no marker file/race).
    record_path: std::path::PathBuf,
    /// Backstop: self-destruct if neither committed nor owner-dead by here (covers a
    /// recycled/hung owner pid). The owner-death path handles the common case promptly.
    deadline: std::time::Duration,
    /// VM artifacts to best-effort remove on self-destruct (this spec file, the CoW
    /// share clones, every vsock host socket) — the disk side of the leak. Mirrors what
    /// `kill_session` scrubs for a recorded session.
    scrub: Vec<std::path::PathBuf>,
    /// The VM's private rootfs clone and the host home that owns it (the VMM's own
    /// `HOME` is the guest's). Removed on self-destruct under the `remove_owned` rule.
    rootfs: Option<(std::path::PathBuf, std::path::PathBuf)>,
}

impl CommitGuard {
    /// Build from the `PILLBOX_COMMIT_*` env, returning `None` (no guard) when any
    /// var is absent/unparsable — a foreground/grader VMM, or a host too old to set
    /// them. ALWAYS clears the vars (even on a partial set) so they never forward
    /// into the guest env at `krun_set_exec`.
    fn from_env(spec: &VmSpec, spec_path: &str) -> Option<Self> {
        let owner = std::env::var(COMMIT_OWNER_PID).ok();
        let record = std::env::var(COMMIT_RECORD).ok();
        let deadline = std::env::var(COMMIT_DEADLINE).ok();
        let home = std::env::var_os(COMMIT_HOME);
        for k in [
            COMMIT_OWNER_PID,
            COMMIT_RECORD,
            COMMIT_DEADLINE,
            COMMIT_HOME,
        ] {
            std::env::remove_var(k);
        }
        let mut guard = Self::new(
            spec,
            spec_path,
            owner.as_deref(),
            record.as_deref(),
            deadline.as_deref(),
        )?;
        guard.rootfs = home.map(|home| (std::path::PathBuf::from(&spec.rootfs), home.into()));
        Some(guard)
    }

    /// Build from the raw `PILLBOX_COMMIT_*` values; `None` when any is absent or
    /// unparsable.
    fn new(
        spec: &VmSpec,
        spec_path: &str,
        owner_pid: Option<&str>,
        record_path: Option<&str>,
        deadline_secs: Option<&str>,
    ) -> Option<Self> {
        let owner_pid: i32 = owner_pid?.parse().ok()?;
        let deadline_secs: u64 = deadline_secs?.parse().ok()?;
        let record_path = record_path?;
        let mut scrub: Vec<std::path::PathBuf> = vec![std::path::PathBuf::from(spec_path)];
        scrub.extend(
            spec.shares
                .iter()
                .map(|s| std::path::PathBuf::from(&s.host_path)),
        );
        scrub.extend(
            spec.vsock
                .iter()
                .map(|v| std::path::PathBuf::from(&v.host_sock)),
        );
        Some(CommitGuard {
            owner_pid,
            record_path: std::path::PathBuf::from(record_path),
            deadline: std::time::Duration::from_secs(deadline_secs),
            scrub,
            rootfs: None,
        })
    }

    /// Poll until the launch commits (record appears → return, VM lives) or is
    /// abandoned (→ scrub artifacts and `exit`, tearing the VM down). Runs in its own
    /// thread beside `krun_start_enter`; never returns on the abandoned path.
    fn watch(self) {
        let start = std::time::Instant::now();
        loop {
            let record_exists = self.record_path.exists();
            // kill(pid,0): 0 ⇒ alive; -1/EPERM ⇒ alive (exists, not signalable);
            // -1/ESRCH ⇒ gone. Only read errno when kill returned -1.
            let owner_alive = unsafe { libc::kill(self.owner_pid, 0) } == 0
                || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
            let past_deadline = start.elapsed() >= self.deadline;
            match commit_state(record_exists, owner_alive, past_deadline) {
                CommitState::Committed => return,
                CommitState::Pending => std::thread::sleep(std::time::Duration::from_millis(300)),
                CommitState::Abandoned => {
                    // Final re-check after a short grace: the launcher may have written
                    // the record and exited between two polls (commit-then-exit is ~instant).
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    if self.record_path.exists() {
                        return;
                    }
                    eprintln!(
                        "krun-vmm: launch abandoned (no session record at {}; owner pid {} gone) \
                         — self-destructing to avoid an orphan microVM",
                        self.record_path.display(),
                        self.owner_pid
                    );
                    self.scrub_abandoned();
                    std::process::exit(70);
                }
            }
        }
    }
}

impl CommitGuard {
    /// Remove what an abandoned launch left on disk: the scrub list, then the private
    /// rootfs clone. Best-effort — the VMM exits next either way.
    fn scrub_abandoned(&self) {
        for p in &self.scrub {
            let _ = std::fs::remove_file(p).or_else(|_| std::fs::remove_dir_all(p));
        }
        // Only a root inside the host home's private VM namespace is removed — the
        // same rule `session rm` applies to a recorded rootfs.
        if let Some((root, home)) = &self.rootfs {
            if let Err(e) = rootfs::remove_owned_under(root, home) {
                eprintln!("krun-vmm: left private rootfs {}: {e:#}", root.display());
            }
        }
    }
}

/// CoW-clone the workspace (so the base is the immutable fork point) and scrub
/// secret files from the clone. Returns the clone dir to share.
fn cow_clone_and_scrub(src: &Path) -> Result<PathBuf> {
    let clone = krun_cache_dir()?
        .join("ws")
        .join(uuid::Uuid::now_v7().simple().to_string());
    if let Some(parent) = clone.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    // CoW-fork via the cross-platform primitive (APFS clonefile / Linux FICLONE
    // reflink). A filesystem with no reflink support degrades to a full copy —
    // still correct, but the per-fork "moves no bytes" promise broke, so say so.
    if cow_clone_dir(src, &clone)? == CloneMethod::Copied {
        eprintln!(
            "pillbox: note: workspace fork fell back to a full copy \
             (filesystem has no reflink support)"
        );
    }
    // A host tree holds no secret file once it is cloned for a guest.
    crate::workspace::scrub::scrub_secrets(&clone)?;
    metadata::prepare_guest_clone_metadata(&clone)?;
    Ok(clone)
}

/// Read the stub→real pairs the parent piped on stdin (JSON `[{stub,real}]`). The
/// env-fork channel: reals arrive here, never via the guest env/argv/VmSpec.
fn read_swap_pairs() -> Vec<vault::CredSwap> {
    use std::io::Read;
    let mut buf = String::new();
    if std::io::stdin().read_to_string(&mut buf).is_err() || buf.trim().is_empty() {
        return Vec::new();
    }
    serde_json::from_str::<Vec<SwapPair>>(&buf)
        .unwrap_or_default()
        .into_iter()
        .map(|p| vault::CredSwap {
            stub: p.stub.into_bytes(),
            real: p.real.into_bytes(),
            hosts: p.hosts,
        })
        .collect()
}

/// CoW-clone the agent's auth home and replace its OAuth tokens with stubs, so the
/// guest mounts *stubbed* creds — the real tokens never enter the VM; the MITM
/// swaps stub→real on the wire. Returns the stubbed-creds dir to mount + the
/// (stub, real) pairs. Anthropic-shaped (`claudeAiOauth` in the credentials file);
/// other agents get the home cloned as-is + no pairs (transparent relay).
fn cow_clone_home(home: &Path) -> Result<PathBuf> {
    let clone = krun_cache_dir()?
        .join("creds")
        .join(uuid::Uuid::now_v7().simple().to_string());
    if let Some(parent) = clone.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    // Same cross-platform CoW fork as the workspace; the creds dir is tiny, so a
    // copy fallback is silent (no per-run byte-movement concern to flag).
    cow_clone_dir(home, &clone)?;
    Ok(clone)
}

/// CoW-clone the auth home and replace its OAuth tokens with stubs (the
/// env-fork): the guest mounts the stubbed clone, the reals reach the MITM
/// out-of-band. Returns the clone + the stub→real swap pairs. Server-mode
/// agents (opencode, non-vault) skip this and mount [`cow_clone_home`] as-is —
/// their real key must reach the provider, so there's nothing to swap.
fn stub_oauth_creds(
    home: &Path,
    spec: &AgentSpec,
    hosts: &[String],
) -> Result<(PathBuf, Vec<SwapPair>, Option<String>)> {
    let clone = cow_clone_home(home)?;
    let mut pairs = Vec::new();
    let mut access_stub = None;
    let creds_rel = Path::new(spec.cred_sentinel.path());
    let text = crate::guest_files::read(&clone, creds_rel)
        .context("read the cloned credential file")?
        .and_then(|bytes| String::from_utf8(bytes).ok());
    if let Some(text) = text {
        if let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&text) {
            // The provider registry is the sole OAuth shape dispatch. Host-proxy
            // and libkrun stubbing are distinct codec operations because libkrun
            // can intentionally withhold a refresh-token release pair.
            if let Some(provider) = crate::vault::providers::provider_for(spec.auth_id) {
                if let Some(codec) = provider.oauth_codec() {
                    let stubbed = codec.libkrun_stub(&mut json);
                    access_stub = stubbed.access_stub;
                    pairs.extend(stubbed.releases.into_iter().map(|release| SwapPair {
                        stub: release.stub,
                        real: release.real,
                        hosts: hosts.to_vec(),
                    }));
                }
            }
            if !pairs.is_empty() {
                let body = serde_json::to_string(&json).context("reserialize stubbed creds")?;
                crate::guest_files::write(&clone, creds_rel, body.as_bytes(), 0o600)
                    .context("write stubbed creds")?;
            }
        }
    }
    Ok((clone, pairs, access_stub))
}

/// The hosts the agent's OAuth credential swap is bound to: ONLY its owning
/// provider's hosts (its API + OAuth/refresh endpoints), never the full
/// cross-provider [`intercepted_hosts`] union. Binding to the union would let a
/// guest replay this agent's OAuth stub onto a *different* provider's host (e.g. a
/// claude stub to `api.openai.com`) and extract the real token there. Reachability
/// (the DNS fence) is a separate axis. Empty when no provider claims the agent — a
/// non-vault agent; the launch guard ([`env_fork_left_real_unstubbed`]) catches a
/// vault-capable agent that nonetheless stubs nothing.
fn oauth_swap_hosts(spec: &AgentSpec) -> Vec<String> {
    crate::vault::providers::provider_for(spec.auth_id)
        .map(|p| p.hosts().iter().map(|h| (*h).to_string()).collect())
        .unwrap_or_default()
}

/// True when the env-fork left a real credential exposed: a vault-capable agent
/// that has an on-disk credentials file but produced no stub pairs would mount the
/// real token into the guest unstubbed (exfiltratable by a prompt-injected agent).
/// `prepare_launch` turns this into a hard launch failure rather than a silent
/// leak. Non-vault agents (opencode, pi) legitimately mount their key as-is, so
/// they're exempt; an agent that isn't logged in (no creds file) has nothing to
/// leak.
fn env_fork_left_real_unstubbed(spec: &AgentSpec, creds_root: &Path, pairs: &[SwapPair]) -> bool {
    spec.vault_capable && pairs.is_empty() && creds_root.join(spec.cred_sentinel).exists()
}

/// Single-quote a shell argument (`'` → `'\''`).
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn unsupported(spec: &AgentSpec, what: &str) -> anyhow::Error {
    PillboxError::usage(
        "run",
        format!(
            "libkrun backend: {what} not supported yet (running `{}`)",
            spec.id
        ),
    )
    .into()
}

const ROOTFS_CACHE_VERSION: &str = "v5";
const ROOTFS_CACHE_MARKER_MAGIC: &str = "pillbox-rootfs-cache/v5";
const MAX_ROOTFS_MARKER_BYTES: u64 = 1_024;

/// Never hand a cached generation to a VMM; each caller owns a writable clone.
fn materialize_rootfs(resolved: &Pillbox) -> Result<rootfs::PrivateRootfs> {
    let backing = rootfs_backing::RootfsBacking::prepare(
        &rootfs_backing::RootfsBacking::krun_dir()?,
        rootfs_backing::RootfsBacking::ordinary_deadline()?,
        &|| false,
    )?;
    let base = materialize_rootfs_base(resolved, &backing)?;
    backing.ensure_same_device(&base)?;
    rootfs::PrivateRootfs::fork(
        &base,
        &backing.namespace(
            "vm-rootfs",
            rootfs_backing::RootfsBacking::ordinary_deadline()?,
            &|| false,
        )?,
    )
}

/// Materialize the runner OCI image into a cached on-disk directory usable as a
/// virtio-fs root (libkrun's `krun_set_root` takes a *directory*, not an image).
/// One-time per concrete image via `docker export`; cached under
/// the verified backing's `rootfs/` namespace. The key includes Docker's image id, not just the
/// tag string, so mutable tags (`:rolling`) rematerialize after `docker pull`
/// instead of reusing an older exported rootfs.
// v3 and earlier were guest-writable; v4 may fold case. Export fresh v5 seeds.
fn materialize_rootfs_base(
    resolved: &Pillbox,
    backing: &rootfs_backing::RootfsBacking,
) -> Result<PathBuf> {
    let (image, _) = oci::resolve_runner_image(resolved);
    let rootfs_root = backing.namespace(
        "rootfs",
        rootfs_backing::RootfsBacking::ordinary_deadline()?,
        &|| false,
    )?;
    // The id-keyed cache needs Docker to resolve the tag → id. When Docker is
    // unreachable (daemon down, image pruned) we can't compute the live key, but
    // a prior materialization may already be on disk — boot from the newest
    // cached generation for this image rather than hard-failing on the daemon.
    let image_id = match oci::image_id(&image) {
        Ok(id) => id,
        Err(_) => {
            if let Some(cache) = find_cached_rootfs(&rootfs_root, &image) {
                eprintln!(
                    "pillbox: note: can't resolve {image} via docker — reusing cached rootfs (may be stale)"
                );
                return Ok(cache);
            }
            return Err(rootfs_unavailable_error(&image));
        }
    };
    let generation = rootfs_generation_dir(&rootfs_root, &image, &image_id);
    let cache = generation.join("rootfs");
    let marker = generation.join(".materialized");
    if rootfs_marker_matches(&marker, &image, &image_id) && plain_directory(&cache) {
        return Ok(cache);
    }
    if generation.exists() {
        bail!(
            "rootfs cache generation {} is incomplete or uses an incompatible materialization format; refusing to replace a directory that may be live (remove it only after confirming no session uses it)",
            generation.display()
        );
    }
    let image_root = rootfs_image_root(&rootfs_root, &image);
    std::fs::create_dir_all(&image_root)
        .with_context(|| format!("create {}", image_root.display()))?;
    eprintln!("pillbox: materializing runner rootfs from {image} (one-time)…");

    let cid = oci::create_container(&image)?;
    if let Err(cause) = std::fs::create_dir(&generation) {
        oci::remove_container(&cid);
        return Err(cause).with_context(|| format!("create {}", generation.display()));
    }
    if let Err(cause) = std::fs::create_dir(&cache) {
        oci::remove_container(&cid);
        let _ = std::fs::remove_dir(&generation);
        return Err(cause).with_context(|| format!("create {}", cache.display()));
    }

    // Stream the container filesystem straight into the cache dir. Both commands'
    // stdio is captured: `run --json`'s machine-readable stdout must stay pure JSON
    // (a leaked line corrupts the surface and the caller loses the session id).
    let export = oci::export_container_into(&cid, &cache);
    oci::remove_container(&cid);
    match export {
        Ok(s) if s.success() => {}
        // Clear the half-populated cache so the next run retries from scratch
        // (the marker is written only on success, but leave nothing partial).
        Ok(s) => {
            let _ = std::fs::remove_dir_all(&generation);
            bail!("rootfs export failed (status {:?})", s.code());
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&generation);
            bail!("rootfs export failed: {e}");
        }
    }
    if let Err(cause) = std::fs::write(&marker, rootfs_marker_contents(&image, &image_id)) {
        let _ = std::fs::remove_dir_all(&generation);
        return Err(cause).context("write rootfs cache marker");
    }
    Ok(cache)
}

/// Accurate, actionable error when the runner image can't be resolved to an id
/// AND no cached rootfs exists. libkrun builds its rootfs by `docker export`-ing
/// the runner image, so a missing image is fatal here — but the *fix* differs by
/// cause. Re-probe the daemon (the inspect in `oci::image_id` already failed)
/// so we never tell a user with Docker running to "start Docker" when the real
/// fix is a `docker pull` or pointing `[runner] image` at a cached tag. Replaces
/// the old blanket "docker unavailable" message, which sent users down the wrong
/// path on the far more common image-absent case.
fn rootfs_unavailable_error(image: &str) -> anyhow::Error {
    let (summary, next) = rootfs_unavailable_message(
        oci::daemon_unreachable(image),
        image,
        &oci::list_runner_images(),
    );
    PillboxError::resource("rootfs materialize", summary)
        .with_next(next)
        .into()
}

/// Build the (summary, next-step) for an unmaterializable rootfs. Pure — splits the
/// daemon-down vs image-absent messaging from the subprocess probe in
/// [`rootfs_unavailable_error`] so it's unit-testable. On image-absent we name the
/// locally-cached runner images, since the actionable fix is usually to set one as
/// `[runner] image` rather than to pull (the published default is often uncached).
fn rootfs_unavailable_message(
    daemon_down: bool,
    image: &str,
    available: &[String],
) -> (String, String) {
    if daemon_down {
        return (
            format!(
                "Docker unreachable and no cached rootfs for `{image}` — libkrun exports the runner rootfs via `docker export`"
            ),
            format!(
                "start Docker, then `docker pull {image}` (or point `[runner] image` at a cached image)"
            ),
        );
    }
    let next = if available.is_empty() {
        format!("`docker pull {image}`, or build the runner image and set `[runner] image`")
    } else {
        format!(
            "`docker pull {image}`, or set `[runner] image` to a locally-cached image: {}",
            available.join(", ")
        )
    };
    (
        format!(
            "runner image `{image}` not present locally — libkrun builds its rootfs from it via `docker export`, which does not pull"
        ),
        next,
    )
}

/// Newest materialized rootfs generation for `image`, or `None`. The fallback
/// when Docker can't resolve the live image id scans only that image's hashed v5
/// namespace. A sibling marker binds each generation's exact image and image id;
/// the guest receives only its `rootfs` child. Legacy generations are ignored.
fn find_cached_rootfs(root: &Path, image: &str) -> Option<PathBuf> {
    let mut best: Option<(PathBuf, std::time::SystemTime)> = None;
    let image_root = rootfs_image_root(root, image);
    if !plain_directory(&image_root) {
        return None;
    }
    for entry in std::fs::read_dir(image_root).ok()?.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let generation = entry.path();
        let marker = generation.join(".materialized");
        let Some(marker_identity) = read_rootfs_marker(&marker) else {
            continue;
        };
        let expected_generation = rootfs_image_id_key(&marker_identity.image_id);
        if marker_identity.image != image
            || generation.file_name().and_then(|name| name.to_str())
                != Some(expected_generation.as_str())
        {
            continue;
        }
        let cache = generation.join("rootfs");
        if !plain_directory(&cache) {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(_, modified)| marker_identity.modified > *modified)
        {
            best = Some((cache, marker_identity.modified));
        }
    }
    best.map(|(cache, _)| cache)
}

fn rootfs_image_ref_key(image: &str) -> String {
    use sha2::{Digest as _, Sha256};

    format!("{:x}", Sha256::digest(image.as_bytes()))
}

fn rootfs_image_id_key(image_id: &str) -> String {
    sanitize(image_id)
}

fn rootfs_image_root(root: &Path, image: &str) -> PathBuf {
    root.join(ROOTFS_CACHE_VERSION)
        .join(rootfs_image_ref_key(image))
}

fn rootfs_generation_dir(root: &Path, image: &str, image_id: &str) -> PathBuf {
    rootfs_image_root(root, image).join(rootfs_image_id_key(image_id))
}

fn rootfs_marker_contents(image: &str, image_id: &str) -> String {
    format!("{ROOTFS_CACHE_MARKER_MAGIC}\n{image}\n{image_id}\n")
}

fn rootfs_marker_matches(marker: &Path, image: &str, image_id: &str) -> bool {
    read_rootfs_marker(marker)
        .is_some_and(|identity| identity.image == image && identity.image_id == image_id)
}

struct RootfsMarker {
    image: String,
    image_id: String,
    modified: std::time::SystemTime,
}

fn read_rootfs_marker(marker: &Path) -> Option<RootfsMarker> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(marker)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_ROOTFS_MARKER_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.by_ref()
        .take(MAX_ROOTFS_MARKER_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_ROOTFS_MARKER_BYTES {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let mut lines = text.lines();
    if lines.next()? != ROOTFS_CACHE_MARKER_MAGIC {
        return None;
    }
    let image = lines.next()?.to_string();
    let image_id = lines.next()?.to_string();
    if image.is_empty() || image_id.is_empty() || lines.next().is_some() {
        return None;
    }
    Some(RootfsMarker {
        image,
        image_id,
        modified: metadata.modified().ok()?,
    })
}

fn plain_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

fn krun_cache_dir() -> Result<PathBuf> {
    Ok(crate::paths::pillbox_root()?.join("krun"))
}

/// How long a run's egress log is kept before a later run prunes it.
const EGRESS_LOG_RETENTION: std::time::Duration = std::time::Duration::from_secs(14 * 24 * 3600);

/// Where a VM's egress fence writes its DNS and TLS decisions: `PILLBOX_KRUN_EGRESS_LOG`, else a
/// fresh file under `~/.pillbox/krun/egress/`. A refusal always lands where a person can read it,
/// since libkrun swallows the VMM child's stderr.
pub(super) fn egress_log_path() -> Option<String> {
    if let Ok(path) = std::env::var("PILLBOX_KRUN_EGRESS_LOG") {
        return Some(path);
    }
    let dir = krun_cache_dir().ok()?.join("egress");
    std::fs::create_dir_all(&dir).ok()?;
    crate::paths::ensure_mode_0700(&dir).ok()?;
    prune_egress_logs(&dir);
    let file = dir.join(format!("{}.log", uuid::Uuid::now_v7().simple()));
    Some(file.to_string_lossy().into_owned())
}

fn prune_egress_logs(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > EGRESS_LOG_RETENTION);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The names the fence refused, sorted and once each, as its log records them: an NXDOMAIN'd
/// lookup (egress.rs `serve_dns`) or a TLS connection whose SNI skipped the resolver (mitm.rs).
/// Each name is cut to hostname characters, since it goes to the user's terminal and the guest
/// chose its bytes.
pub(super) fn egress_refusals(log: &str) -> Vec<String> {
    let mut names: Vec<String> = log
        .lines()
        .filter_map(|line| {
            let rest = line
                .split("] NXDOMAIN \"")
                .nth(1)
                .or_else(|| line.split("] DENY sni=\"").nth(1))?;
            let quoted = rest.split('"').next()?;
            Some(
                quoted
                    .chars()
                    .take(253)
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                            c
                        } else {
                            '?'
                        }
                    })
                    .collect(),
            )
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Filesystem-safe cache key for an image ref (`a/b:c` → `a_b_c`).
fn sanitize(image: &str) -> String {
    image
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn cstr(s: &str) -> CString {
    CString::new(s).expect("rootfs/exec path contains an interior NUL")
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_home_whose_credential_is_hard_linked_still_stubs_in_its_clone() {
        use std::os::unix::fs::MetadataExt;
        crate::test_util::with_isolated_home("libkrun-hard-linked-creds", || {
            let src = tempfile::tempdir().unwrap();
            let home = src.path().join("home");
            let creds = home.join(crate::agents::CLAUDE.cred_sentinel.path());
            std::fs::create_dir_all(creds.parent().unwrap()).unwrap();
            let real =
                r#"{"claudeAiOauth":{"accessToken":"real-access","refreshToken":"real-refresh"}}"#;
            std::fs::write(&creds, real).unwrap();
            std::fs::hard_link(&creds, src.path().join("backup.json")).unwrap();
            assert_eq!(std::fs::metadata(&creds).unwrap().nlink(), 2);

            let (clone, pairs, access_stub) = super::stub_oauth_creds(
                &home,
                &crate::agents::CLAUDE,
                &["api.anthropic.com".into()],
            )
            .expect("a hard-linked source credential still launches");
            let cloned = clone.join(crate::agents::CLAUDE.cred_sentinel.path());
            // The clone holds its own copy: one link, so the clone's hard-link refusal never fires.
            assert_eq!(std::fs::metadata(&cloned).unwrap().nlink(), 1);
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[0].real, "real-access");
            let text = std::fs::read_to_string(&cloned).unwrap();
            assert!(!text.contains("real-access") && !text.contains("real-refresh"));
            assert!(text.contains(access_stub.as_deref().unwrap()));
            // The source home is untouched.
            assert_eq!(std::fs::read_to_string(&creds).unwrap(), real);
            std::fs::remove_dir_all(&clone).unwrap();
        });
    }

    #[test]
    fn egress_refusals_lists_each_refused_name_once() {
        use super::egress::{deny_sni_line, nxdomain_line};
        let log = [
            nxdomain_line("metadata.google.internal"),
            "krun-egress: [dns] api.anthropic.com → A 10.0.2.2 (allowlisted, pinned)".into(),
            "krun-egress: [mitm] ALLOW sni=\"api.anthropic.com\" → DNS-pinned, terminating".into(),
            deny_sni_line("evil.example", "SNI not resolved via our resolver"),
            nxdomain_line("metadata.google.internal"),
        ]
        .join("\n");
        assert_eq!(
            super::egress_refusals(&log),
            vec![
                "evil.example".to_string(),
                "metadata.google.internal".to_string()
            ]
        );
        assert!(super::egress_refusals("").is_empty());
    }

    #[test]
    fn egress_refusals_never_echo_terminal_control_bytes() {
        let hostile = "x\u{1b}]52;c;cG93bmVk\u{7}\nkrun-egress: forged.example";
        let log = super::egress::nxdomain_line(hostile);
        let names = super::egress_refusals(&log);
        assert_eq!(names.len(), 1);
        assert!(names[0]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '?')));
    }

    use std::process::Command;

    use base64::Engine as _;

    use super::{
        env_fork_left_real_unstubbed, find_cached_rootfs, krun_cache_dir, oauth_swap_hosts,
        rootfs_generation_dir, rootfs_image_ref_key, rootfs_image_root, rootfs_marker_contents,
        rootfs_marker_matches, rootfs_unavailable_message, SwapPair, MAX_ROOTFS_MARKER_BYTES,
        ROOTFS_CACHE_MARKER_MAGIC, ROOTFS_CACHE_VERSION,
    };
    use crate::agents::{CLAUDE, CODEX, PI};
    use crate::sandbox::oci::ROOTFS_TAR_EXTRACT_FLAG;

    fn codec_stub(
        provider_id: &str,
        json: &mut serde_json::Value,
        hosts: &[String],
    ) -> (Option<String>, Vec<SwapPair>) {
        let provider = crate::vault::providers::provider_for(provider_id).unwrap();
        let stubbed = provider.oauth_codec().unwrap().libkrun_stub(json);
        let pairs = stubbed
            .releases
            .into_iter()
            .map(|release| SwapPair {
                stub: release.stub,
                real: release.real,
                hosts: hosts.to_vec(),
            })
            .collect();
        (stubbed.access_stub, pairs)
    }

    #[test]
    fn stub_claude_oauth_postdates_expiry_and_swaps_tokens() {
        // Realistic reals: mint_oauth_stub derives the stub from the real's `sk-ant`
        // type prefix, so the fixture must carry that shape.
        let real_access = "sk-ant-oat01-REALACCESSBODYxyz";
        let real_refresh = "sk-ant-ort01-REALREFRESHBODYxyz";
        let mut json = serde_json::json!({
            "claudeAiOauth": {
                "accessToken": real_access,
                "refreshToken": real_refresh,
                "expiresAt": 1_700_000_000_000_u64,
                "subscriptionType": "pro",
            }
        });
        let hosts = vec!["api.anthropic.com".to_string()];
        let (access_stub, pairs) = codec_stub("claude", &mut json, &hosts);

        let oauth = json.get("claudeAiOauth").unwrap();
        // Broker move: the guest-mounted stub is post-dated to year 2100 so the agent
        // never refreshes itself (the host-side pre-refresh + MITM own rotation).
        assert_eq!(
            oauth.get("expiresAt").and_then(|v| v.as_u64()),
            Some(crate::vault::STUB_FAR_FUTURE_EXPIRES_AT_MS)
        );
        // Real tokens replaced with stubs in the file the guest sees (the stub keeps
        // the public `sk-ant` type prefix but never the secret body)…
        let access = oauth.get("accessToken").and_then(|v| v.as_str()).unwrap();
        let refresh = oauth.get("refreshToken").and_then(|v| v.as_str()).unwrap();
        assert!(access.starts_with("sk-ant-oat01-") && access != real_access);
        assert!(refresh.starts_with("sk-ant-ort01-") && refresh != real_refresh);
        assert!(!access.contains("REALACCESSBODY") && !refresh.contains("REALREFRESHBODY"));
        // The returned access stub is exactly the file's accessToken stub — what broker
        // JIT refresh keys on to find the swap pair to keep fresh.
        assert_eq!(access_stub.as_deref(), Some(access));
        // Only the real access token lives in an out-of-band release pair. The
        // refresh token stays host-broker-only and can never be released by MITM.
        assert!(pairs.iter().any(|p| p.real == real_access));
        assert_eq!(pairs.len(), 1);
        assert!(pairs.iter().all(|p| p.real != real_refresh));
        // Other fields preserved.
        assert_eq!(
            oauth.get("subscriptionType").and_then(|v| v.as_str()),
            Some("pro")
        );
    }

    fn gen_dir(
        root: &std::path::Path,
        image: &str,
        image_id: &str,
        marker_contents: Option<String>,
        age_secs: u64,
    ) -> std::path::PathBuf {
        let generation = rootfs_generation_dir(root, image, image_id);
        std::fs::create_dir_all(generation.join("rootfs")).unwrap();
        if let Some(contents) = marker_contents {
            let path = generation.join(".materialized");
            let f = std::fs::File::create(&path).unwrap();
            use std::io::Write;
            (&f).write_all(contents.as_bytes()).unwrap();
            // Make newest-generation selection deterministic without sleeping.
            let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
            f.set_modified(when).unwrap();
        }
        generation
    }

    #[test]
    fn find_cached_rootfs_picks_newest_current_generation_and_rejects_legacy() {
        let root = tempfile::tempdir().unwrap();
        let image = "ghcr.io/vu1n/pillbox:rolling";
        let old_id = "sha256:1111";
        let new_id = "sha256:2222";
        gen_dir(
            root.path(),
            image,
            old_id,
            Some(rootfs_marker_contents(image, old_id)),
            100,
        );
        let new_generation = gen_dir(
            root.path(),
            image,
            new_id,
            Some(rootfs_marker_contents(image, new_id)),
            10,
        );
        let legacy = root
            .path()
            .join("ghcr_io_vu1n_pillbox_rolling_sha256_3333_v2");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(
            legacy.join(".materialized"),
            format!("{image}\nsha256:3333\n"),
        )
        .unwrap();

        let contaminated = root
            .path()
            .join("v4")
            .join(rootfs_image_ref_key(image))
            .join("sha256_4444");
        std::fs::create_dir_all(contaminated.join("rootfs")).unwrap();
        std::fs::write(
            contaminated.join(".materialized"),
            format!("pillbox-rootfs-cache/v4\n{image}\nsha256:4444\n"),
        )
        .unwrap();
        // A v4 marker may be case-folded and cannot seed a v5 VM.
        std::fs::File::open(contaminated.join(".materialized"))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::now()))
            .unwrap();
        let hit = find_cached_rootfs(root.path(), image).expect("a matching generation");
        assert_eq!(hit, new_generation.join("rootfs"));
    }

    #[test]
    fn find_cached_rootfs_ignores_non_matching_markerless_and_misnamed() {
        let root = tempfile::tempdir().unwrap();
        gen_dir(
            root.path(),
            "some/other:image",
            "sha256:1",
            Some(rootfs_marker_contents("some/other:image", "sha256:1")),
            0,
        );
        let image = "ghcr.io/vu1n/pillbox:rolling";
        gen_dir(root.path(), image, "sha256:2", None, 0);
        let misnamed = rootfs_image_root(root.path(), image).join("wrong-key");
        std::fs::create_dir_all(misnamed.join("rootfs")).unwrap();
        std::fs::write(
            misnamed.join(".materialized"),
            rootfs_marker_contents(image, "sha256:3"),
        )
        .unwrap();
        assert!(find_cached_rootfs(root.path(), image).is_none());
    }

    #[test]
    fn find_cached_rootfs_empty_root_is_none() {
        let root = tempfile::tempdir().unwrap();
        assert!(find_cached_rootfs(root.path(), "anything").is_none());
    }

    #[test]
    fn rootfs_marker_fast_path_requires_current_exact_identity() {
        let fixture = tempfile::tempdir().unwrap();
        let marker = fixture.path().join(".materialized");
        let image = "pillbox-runner:dev";
        let image_id = "sha256:current";
        for (contents, expected) in [
            (rootfs_marker_contents(image, image_id), true),
            (
                format!("pillbox-rootfs-cache/v3\n{image}\n{image_id}\n"),
                false,
            ),
            (
                rootfs_marker_contents("pillbox-runner:latest", image_id),
                false,
            ),
            (rootfs_marker_contents(image, "sha256:other"), false),
            (
                format!("pillbox-rootfs-cache/v3\n{image}\n{image_id}\nextra\n"),
                false,
            ),
        ] {
            std::fs::write(&marker, contents).unwrap();
            assert_eq!(rootfs_marker_matches(&marker, image, image_id), expected);
        }
    }

    #[test]
    fn rootfs_image_ref_hash_separates_sanitize_aliases_and_matches_build_script() {
        let dashed = "foo-bar:baz";
        let slashed = "foo/bar:baz";
        assert_ne!(rootfs_image_ref_key(dashed), rootfs_image_ref_key(slashed));
        assert_eq!(
            ROOTFS_CACHE_MARKER_MAGIC,
            format!("pillbox-rootfs-cache/{ROOTFS_CACHE_VERSION}")
        );

        let script =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/build-runner.sh");
        let output = Command::new("bash")
            .arg(script)
            .args(["--print-rootfs-cache-namespace", dashed])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            format!("{ROOTFS_CACHE_VERSION}/{}", rootfs_image_ref_key(dashed))
        );
    }

    #[cfg(unix)]
    #[test]
    fn rootfs_marker_read_is_bounded_nofollow_and_regular_file_only() {
        use std::os::unix::fs::symlink;

        let fixture = tempfile::tempdir().unwrap();
        let marker = fixture.path().join(".materialized");
        let target = fixture.path().join("target");
        let image = "pillbox-runner:dev";
        let image_id = "sha256:current";
        std::fs::write(&target, rootfs_marker_contents(image, image_id)).unwrap();
        symlink(&target, &marker).unwrap();
        assert!(!rootfs_marker_matches(&marker, image, image_id));

        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();
        assert!(!rootfs_marker_matches(&marker, image, image_id));
        assert!(!rootfs_marker_matches(
            std::path::Path::new("/dev/zero"),
            image,
            image_id
        ));

        std::fs::remove_dir(&marker).unwrap();
        std::fs::write(&marker, vec![b'x'; (MAX_ROOTFS_MARKER_BYTES + 1) as usize]).unwrap();
        assert!(!rootfs_marker_matches(&marker, image, image_id));
    }

    #[test]
    fn rootfs_authority_marker_is_sibling_to_guest_served_root() {
        let root = tempfile::tempdir().unwrap();
        let generation = rootfs_generation_dir(root.path(), "pillbox-runner:dev", "sha256:current");
        let guest_root = generation.join("rootfs");
        let marker = generation.join(".materialized");
        assert_eq!(guest_root.parent(), marker.parent());
        assert!(!marker.starts_with(&guest_root));
    }

    #[cfg(unix)]
    #[test]
    fn rootfs_cache_stays_beneath_the_private_pillbox_root() {
        use std::os::unix::fs::PermissionsExt as _;

        crate::test_util::with_isolated_home("rootfs-cache-private", || {
            let cache = krun_cache_dir().unwrap();
            let private_root = cache.parent().unwrap();
            let mode = std::fs::metadata(private_root)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            assert_eq!(mode, 0o700);
        });
    }

    #[cfg(unix)]
    #[test]
    fn rootfs_tar_extraction_preserves_sticky_world_writable_mode() {
        use std::os::unix::fs::PermissionsExt as _;

        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("source");
        let extracted = fixture.path().join("extracted");
        let archive = fixture.path().join("rootfs.tar");
        std::fs::create_dir_all(source.join("tmp")).unwrap();
        std::fs::create_dir_all(&extracted).unwrap();
        std::fs::set_permissions(source.join("tmp"), std::fs::Permissions::from_mode(0o1777))
            .unwrap();
        assert!(Command::new("tar")
            .args(["-C", source.to_str().unwrap(), "-cf"])
            .arg(&archive)
            .arg("tmp")
            .status()
            .unwrap()
            .success());
        assert!(Command::new("tar")
            .args(["-C", extracted.to_str().unwrap(), ROOTFS_TAR_EXTRACT_FLAG])
            .arg(&archive)
            .status()
            .unwrap()
            .success());

        let mode = std::fs::metadata(extracted.join("tmp"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o1777);
    }

    #[test]
    fn rootfs_unavailable_daemon_down_says_start_docker() {
        let (summary, next) =
            rootfs_unavailable_message(true, "ghcr.io/vu1n/pillbox-runner:latest", &[]);
        assert!(summary.contains("Docker unreachable"), "{summary}");
        assert!(next.contains("start Docker"), "{next}");
        // Must NOT mislead into "image not present" when the daemon is the problem.
        assert!(!summary.contains("not present locally"), "{summary}");
    }

    #[test]
    fn rootfs_unavailable_image_absent_lists_cached_and_does_not_say_start_docker() {
        // Daemon up, image absent: the actionable fix is pull-or-set-cascade, NOT
        // "start Docker" — the old blanket message's exact failure mode.
        let avail = vec![
            "pillbox-runner:dev".to_string(),
            "pillbox-runner:latest".to_string(),
        ];
        let (summary, next) =
            rootfs_unavailable_message(false, "ghcr.io/vu1n/pillbox-runner:latest", &avail);
        assert!(summary.contains("not present locally"), "{summary}");
        assert!(!next.contains("start Docker"), "{next}");
        assert!(next.contains("[runner] image"), "{next}");
        assert!(next.contains("pillbox-runner:dev"), "{next}");
    }

    #[test]
    fn rootfs_unavailable_image_absent_no_cache_suggests_build() {
        let (_summary, next) =
            rootfs_unavailable_message(false, "ghcr.io/vu1n/pillbox-runner:latest", &[]);
        assert!(next.contains("build the runner image"), "{next}");
    }

    #[test]
    fn mint_stub_keeps_type_prefix_not_the_secret_body() {
        // Anthropic OAuth tokens are sk-ant-oat01-<base64url> and the body can
        // contain hyphens — the stub must keep only the type prefix, never the body.
        let real = "sk-ant-oat01-3WY-itf8QpVP38ipXjip-SECRETBODYxyz";
        let mut json = serde_json::json!({
            "claudeAiOauth": { "accessToken": real, "refreshToken": "sk-ant-ort01-refresh" }
        });
        let (first, _) = codec_stub("claude", &mut json, &[]);
        let stub = first.unwrap();
        assert!(
            stub.starts_with("sk-ant-oat01-pllbxstub"),
            "stub leaked shape: {stub}"
        );
        assert!(!stub.contains("3WY"), "stub leaked body: {stub}");
        assert!(!stub.contains("SECRETBODYxyz"), "stub leaked body: {stub}");
        assert_ne!(stub, real);
        // Distinct each call (uuid suffix).
        let mut again = serde_json::json!({
            "claudeAiOauth": { "accessToken": real, "refreshToken": "sk-ant-ort01-refresh" }
        });
        assert_ne!(codec_stub("claude", &mut again, &[]).0.unwrap(), stub);
    }

    #[test]
    fn oauth_swap_hosts_binds_to_only_the_owning_provider() {
        // claude's OAuth swap binds to Anthropic's hosts — and MUST NOT include
        // another provider's host (the cross-host replay the binding closes).
        let hosts = oauth_swap_hosts(&CLAUDE);
        assert!(
            hosts.iter().any(|h| h == "api.anthropic.com"),
            "got: {hosts:?}"
        );
        assert!(
            !hosts.iter().any(|h| h == "api.openai.com"),
            "leaked openai host: {hosts:?}"
        );
        assert!(
            !hosts.iter().any(|h| h == "api.github.com"),
            "leaked github host: {hosts:?}"
        );
        // codex binds to its own (OpenAI ChatGPT) hosts, not anthropic's.
        let codex = oauth_swap_hosts(&CODEX);
        assert!(codex.iter().any(|h| h == "chatgpt.com"), "got: {codex:?}");
        assert!(
            !codex.iter().any(|h| h == "api.anthropic.com"),
            "leaked anthropic host: {codex:?}"
        );
        // pi has no vault provider → no swap hosts at all.
        assert!(oauth_swap_hosts(&PI).is_empty());
    }

    #[test]
    fn env_fork_guard_fires_for_vault_agent_with_unstubbed_creds() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        // A vault-capable agent (codex) with a creds file but zero stub pairs means
        // the env-fork didn't understand its shape → must be flagged (the real
        // token would otherwise mount unstubbed).
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(home.join(CODEX.cred_sentinel), "{}").unwrap();
        assert!(env_fork_left_real_unstubbed(&CODEX, home, &[]));
        // Once pairs are minted, it's fine.
        let pair = SwapPair {
            stub: "s".into(),
            real: "r".into(),
            hosts: vec![],
        };
        assert!(!env_fork_left_real_unstubbed(
            &CODEX,
            home,
            std::slice::from_ref(&pair)
        ));
        // A non-vault agent (pi) mounts its key as-is by design — never flagged.
        std::fs::create_dir_all(home.join(".pi/agent")).unwrap();
        std::fs::write(home.join(PI.cred_sentinel), "{}").unwrap();
        assert!(!env_fork_left_real_unstubbed(&PI, home, &[]));
        // Not logged in (no creds file) → nothing to leak.
        let empty = tempfile::tempdir().unwrap();
        assert!(!env_fork_left_real_unstubbed(&CODEX, empty.path(), &[]));
    }

    #[test]
    fn mint_stub_does_not_leak_short_or_odd_tokens() {
        // A token with <4 hyphen segments has no clear type/body split, so the
        // prefix must be synthetic — never any of the real bytes.
        for real in ["sk-secret", "justonesecretword", "sk-ant-secretbody"] {
            let mut json = serde_json::json!({
                "claudeAiOauth": { "accessToken": real, "refreshToken": "sk-ant-ort01-refresh" }
            });
            let stub = codec_stub("claude", &mut json, &[]).0.unwrap();
            assert!(
                stub.starts_with("pllbx-pllbxstub"),
                "short token leaked shape: {stub}"
            );
            assert!(!stub.contains("secret"), "short token leaked body: {stub}");
        }
    }

    #[test]
    fn stub_codex_oauth_stubs_chatgpt_tokens_without_leaking_them() {
        // codex ChatGPT-mode auth.json: the access token is a JWT whose base64url
        // body contains '-' (the exact shape mint_oauth_stub would leak), the
        // refresh token is opaque. Both guest values share NO bytes with the real,
        // and only access gets a release pair; refresh is broker-only.
        let real_access = "eyJhbGciOiJSUzI1NiJ9.PA-YL0AD-with-dashes.SIGSEG";
        let real_refresh = "rt-OPAQUE-SECRETBODY";
        let mut json = serde_json::json!({
            "auth_mode": "ChatGPT",
            "tokens": {
                "id_token": "ID_TOKEN_UNTOUCHED",
                "access_token": real_access,
                "refresh_token": real_refresh,
                "account_id": "acc-123",
            },
        });
        let hosts = vec!["chatgpt.com".to_string()];
        let (access_stub, pairs) = codec_stub("codex", &mut json, &hosts);

        let tokens = &json["tokens"];
        let stub_access = tokens["access_token"].as_str().unwrap();
        // The returned access stub is the file's access_token stub and identifies
        // the pair JIT refresh updates.
        assert_eq!(access_stub.as_deref(), Some(stub_access));
        let stub_refresh = tokens["refresh_token"].as_str().unwrap();
        let parts = stub_access.split('.').collect::<Vec<_>>();
        assert_eq!(parts.len(), 3, "access stub must be a JWT");
        assert!(parts[2].starts_with("pb-codex-oat-pllbxstub"));
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(parts[1])
            .unwrap();
        let claims: serde_json::Value = serde_json::from_slice(&claims).unwrap();
        assert_eq!(
            claims.get("exp").and_then(|v| v.as_u64()),
            Some(crate::vault::STUB_FAR_FUTURE_EXPIRES_AT_MS / 1000)
        );
        assert!(stub_refresh.starts_with("pb-codex-ort-"), "{stub_refresh}");
        // No real-token bytes leak into the stubs (the JWT-body '-' footgun).
        for leak in ["PA-YL0AD", "with-dashes", "SIGSEG", "OPAQUE", "SECRETBODY"] {
            assert!(!stub_access.contains(leak), "access stub leaked {leak}");
            assert!(!stub_refresh.contains(leak), "refresh stub leaked {leak}");
        }
        // Non-credential fields are left intact.
        assert_eq!(tokens["id_token"], "ID_TOKEN_UNTOUCHED");
        assert_eq!(tokens["account_id"], "acc-123");

        // Refresh has no release pair: unexpected guest refresh fails closed and
        // can never receive real rotated tokens in its response.
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].real, real_access);
        assert_ne!(pairs[0].real, real_refresh);
        assert!(pairs.iter().all(|p| p.hosts == hosts));
    }

    #[test]
    fn stub_codex_oauth_skips_apikey_mode() {
        // ApiKey-mode auth.json has no `tokens` block — nothing to stub, so the
        // launch guard fires (codex --vault is rejected for ApiKey mode anyway).
        let mut json = serde_json::json!({ "OPENAI_API_KEY": "sk-real" });
        let (access_stub, pairs) = codec_stub("codex", &mut json, &["chatgpt.com".into()]);
        assert!(access_stub.is_none());
        assert!(pairs.is_empty());
    }

    #[test]
    fn mint_codex_access_stub_is_unique_and_far_future() {
        let make = || {
            let mut json = serde_json::json!({
                "tokens": { "access_token": "a.b.c", "refresh_token": "r" }
            });
            codec_stub("codex", &mut json, &[]).0.unwrap()
        };
        let a = make();
        let b = make();
        assert_ne!(a, b);
        for stub in [a, b] {
            let parts = stub.split('.').collect::<Vec<_>>();
            assert_eq!(parts.len(), 3);
            assert!(parts[2].starts_with("pb-codex-oat-pllbxstub"));
            let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(parts[1])
                .unwrap();
            let claims: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(
                claims.get("exp").and_then(|v| v.as_u64()),
                Some(crate::vault::STUB_FAR_FUTURE_EXPIRES_AT_MS / 1000)
            );
        }
    }

    use super::{commit_state, CommitState};

    #[test]
    fn commit_state_record_present_always_commits() {
        // The record is the commit signal: once it exists, the launch is committed —
        // independent of owner liveness or deadline (don't self-destruct a live session
        // whose owner CLI has since exited, the normal detached steady state).
        assert_eq!(commit_state(true, true, false), CommitState::Committed);
        assert_eq!(commit_state(true, false, false), CommitState::Committed);
        assert_eq!(commit_state(true, false, true), CommitState::Committed);
    }

    #[test]
    fn commit_state_no_record_and_owner_alive_waits() {
        // Bring-up still in progress: launcher alive, record not yet written, deadline
        // not reached → keep waiting, never self-destruct.
        assert_eq!(commit_state(false, true, false), CommitState::Pending);
    }

    #[test]
    fn commit_state_no_record_and_owner_dead_is_abandoned() {
        // The leak case: launcher (e.g. a watchdog `kill -9`'d `run`) gone before it
        // committed → abandoned → self-destruct.
        assert_eq!(commit_state(false, false, false), CommitState::Abandoned);
    }

    #[test]
    fn commit_state_no_record_past_deadline_is_abandoned() {
        // Backstop: owner pid still "alive" (recycled or hung) but the deadline passed
        // with no record → abandoned anyway, so an uncommitted VM can't wait forever.
        assert_eq!(commit_state(false, true, true), CommitState::Abandoned);
    }

    #[test]
    fn egress_login_defaults_false_and_vsock_defaults_empty() {
        // A spec without the keys (every non-login launch's serde shape) must never
        // open the token endpoints or invent a vsock channel.
        let egress: super::EgressSpec =
            serde_json::from_str(r#"{"allowlist":[],"log_path":null,"ca_dir":null}"#).unwrap();
        assert!(!egress.opens_token_endpoints());
        let spec: super::VmSpec = serde_json::from_str(
            r#"{"rootfs":"/r","vcpus":1,"ram_mib":256,"shares":[],"exec":["/bin/true"],"egress":null}"#,
        )
        .unwrap();
        assert!(spec.vsock.is_empty());
    }

    #[test]
    fn commit_guard_scrubs_every_vsock_host_socket() {
        let spec: super::VmSpec = serde_json::from_str(
            r#"{"rootfs":"/r","vcpus":1,"ram_mib":256,"shares":[],"exec":["/bin/true"],"egress":null,
                "vsock":[{"port":1024,"host_sock":"/tmp/a.sock","listen":true},
                         {"port":1026,"host_sock":"/tmp/b.sock"}]}"#,
        )
        .unwrap();
        let guard = super::CommitGuard::new(
            &spec,
            "/tmp/spec.json",
            Some("1"),
            Some("/tmp/record.toml"),
            Some("5"),
        )
        .unwrap();
        for p in ["/tmp/spec.json", "/tmp/a.sock", "/tmp/b.sock"] {
            assert!(
                guard.scrub.contains(&std::path::PathBuf::from(p)),
                "{p} not scrubbed"
            );
        }
        assert!(super::CommitGuard::new(&spec, "/s", None, Some("/r"), Some("5")).is_none());
        assert!(super::CommitGuard::new(&spec, "/s", Some("x"), Some("/r"), Some("5")).is_none());
    }

    #[test]
    fn watch_returns_without_self_destruct_when_record_present() {
        // The catastrophic case to rule out: a COMMITTED session (record file present)
        // must never self-destruct. `watch()` must return promptly here; had it wrongly
        // taken the Abandoned branch it would `exit(70)` and kill this whole test binary
        // — so the test passing IS the proof. Record present + owner alive (this pid).
        let rec = tempfile::NamedTempFile::new().unwrap();
        let guard = super::CommitGuard {
            owner_pid: std::process::id() as i32,
            record_path: rec.path().to_path_buf(),
            deadline: std::time::Duration::from_secs(5),
            scrub: Vec::new(),
            rootfs: None,
        };
        guard.watch();
    }

    #[test]
    fn an_abandoned_launch_removes_its_private_rootfs_and_nothing_outside_the_namespace() {
        crate::test_util::with_isolated_home("commit-guard-rootfs", || {
            let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
            let krun = super::rootfs_backing::RootfsBacking::krun_dir_for_home(&home).unwrap();
            // A legacy-namespace clone needs no mounted backing, so this runs anywhere.
            let root = krun.join("vm-rootfs/vm-abandoned/rootfs");
            std::fs::create_dir_all(root.join("etc")).unwrap();
            std::fs::write(root.join("etc/hostname"), b"guest").unwrap();
            let outside = home.join("not-a-vm/rootfs");
            std::fs::create_dir_all(&outside).unwrap();

            let spec_file = home.join("spec.json");
            std::fs::write(&spec_file, b"{}").unwrap();
            let spec: super::VmSpec = serde_json::from_str(&format!(
                r#"{{"rootfs":{:?},"vcpus":1,"ram_mib":256,"shares":[],"exec":["/bin/true"],"egress":null}}"#,
                root.to_str().unwrap()
            ))
            .unwrap();
            let mut guard = super::CommitGuard::new(
                &spec,
                spec_file.to_str().unwrap(),
                Some("1"),
                Some("/nonexistent/record.toml"),
                Some("5"),
            )
            .unwrap();
            guard.rootfs = Some((std::path::PathBuf::from(&spec.rootfs), home.clone()));
            guard.scrub_abandoned();
            assert!(!spec_file.exists(), "spec scrubbed");
            assert!(!root.parent().unwrap().exists(), "private rootfs removed");

            guard.rootfs = Some((outside.clone(), home.clone()));
            guard.scrub_abandoned();
            assert!(outside.exists(), "a root outside the namespace is refused");
        });
    }

    #[test]
    fn a_reparented_vmm_command_arms_the_commit_guard_and_the_child_clears_it() {
        crate::test_util::with_isolated_home("commit-guard-env", || {
            let home = std::env::var_os("HOME").unwrap();
            let record = std::path::Path::new("/r/record.toml");
            let cmd = super::session::vmm_command_for(
                std::path::Path::new("/bin/pillbox"),
                std::path::Path::new("/s/spec.json"),
                super::session::VmmTether::Reparented { record },
            );
            let names = [
                super::COMMIT_OWNER_PID,
                super::COMMIT_RECORD,
                super::COMMIT_DEADLINE,
                super::COMMIT_HOME,
            ];
            // Replay the command's commit env as the child sees it.
            for (k, v) in cmd.get_envs() {
                if let (Some(k), Some(v)) = (k.to_str(), v) {
                    if names.contains(&k) {
                        std::env::set_var(k, v);
                    }
                }
            }
            let spec: super::VmSpec = serde_json::from_str(
                r#"{"rootfs":"/r/vm-x/rootfs","vcpus":1,"ram_mib":256,"shares":[],"exec":["/bin/true"],"egress":null}"#,
            )
            .unwrap();
            let guard = super::CommitGuard::from_env(&spec, "/s/spec.json")
                .expect("every commit var reached the child");
            assert_eq!(guard.owner_pid, std::process::id() as i32);
            assert_eq!(guard.record_path, record);
            assert_eq!(
                guard.rootfs,
                Some(("/r/vm-x/rootfs".into(), std::path::PathBuf::from(home)))
            );
            for name in names {
                assert!(
                    std::env::var_os(name).is_none(),
                    "{name} would reach the guest"
                );
            }
        });
    }
}
