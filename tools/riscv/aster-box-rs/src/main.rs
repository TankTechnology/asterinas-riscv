// SPDX-License-Identifier: MPL-2.0
// aster-box-rs: Zero-dependency single-binary Rust sandbox engine for Asterinas Agentic OS.
// Uses direct Linux syscalls (mount, umount2, unshare, chroot, prctl, fork, execvp) with
// zero Python or subprocess overhead — achieving < 2 ms cold sandbox creation on silicon.

use std::collections::BTreeMap;
use std::env;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// --- Direct C / Linux ABI bindings (zero external crates) ---
#[allow(non_camel_case_types)]
mod ffi_types {
    pub type c_int = i32;
    pub type c_ulong = usize;
    pub type c_char = core::ffi::c_char;
    pub type mode_t = u32;
    pub type dev_t = u64;
    pub type pid_t = i32;
}
use ffi_types::*;

const MS_RDONLY: c_ulong = 1;
const MS_NOSUID: c_ulong = 2;
const MS_NODEV: c_ulong = 4;
const MS_NOEXEC: c_ulong = 8;
const MS_REMOUNT: c_ulong = 32;
const MS_BIND: c_ulong = 4096;
const MS_REC: c_ulong = 16384;
const MS_PRIVATE: c_ulong = 1 << 18;
const MNT_DETACH: c_int = 2;

const CLONE_NEWNS: c_int = 0x0002_0000;
const CLONE_NEWUTS: c_int = 0x0400_0000;
const CLONE_NEWIPC: c_int = 0x0800_0000;
const CLONE_NEWPID: c_int = 0x2000_0000;

const PR_SET_NO_NEW_PRIVS: c_int = 38;
const PR_SET_SECCOMP: c_int = 22;
const SECCOMP_MODE_FILTER: c_ulong = 2;
const PR_ASTER_AGENT_POLICY: c_int = 0x5354_0010;

const S_IFCHR: mode_t = 0o020_000;

#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

extern "C" {
    fn mount(
        source: *const c_char,
        target: *const c_char,
        filesystemtype: *const c_char,
        mountflags: c_ulong,
        data: *const core::ffi::c_void,
    ) -> c_int;
    fn umount2(target: *const c_char, flags: c_int) -> c_int;
    fn unshare(flags: c_int) -> c_int;
    fn fork() -> pid_t;
    fn waitpid(pid: pid_t, status: *mut c_int, options: c_int) -> pid_t;
    fn chroot(path: *const c_char) -> c_int;
    fn chdir(path: *const c_char) -> c_int;
    fn sethostname(name: *const c_char, len: usize) -> c_int;
    fn prctl(
        option: c_int,
        arg2: c_ulong,
        arg3: c_ulong,
        arg4: c_ulong,
        arg5: c_ulong,
    ) -> c_int;
    fn execvp(file: *const c_char, argv: *const *const c_char) -> c_int;
    fn _exit(status: c_int) -> !;
    fn mknod(pathname: *const c_char, mode: mode_t, dev: dev_t) -> c_int;
    fn chmod(pathname: *const c_char, mode: mode_t) -> c_int;
    fn getpid() -> pid_t;
    fn kill(pid: pid_t, sig: c_int) -> c_int;
}

fn cstr(s: &str) -> CString {
    CString::new(s).expect("CString contains interior NUL")
}

fn cpath(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).expect("Path contains interior NUL")
}

fn makedev(major: u64, minor: u64) -> dev_t {
    ((major & 0xfff) << 8)
        | (minor & 0xff)
        | ((minor & !0xff) << 12)
        | ((major & !0xfff) << 32)
}

fn state_dir() -> PathBuf {
    env::var("ASTER_BOX_STATE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/var/lib/aster-box"))
}

fn base_dir() -> PathBuf {
    state_dir().join("base")
}

fn boxes_dir() -> PathBuf {
    state_dir().join("boxes")
}

fn snaps_dir() -> PathBuf {
    state_dir().join("snapshots")
}

fn cg_root() -> PathBuf {
    PathBuf::from("/sys/fs/cgroup")
}

fn cg_parent() -> PathBuf {
    cg_root().join("aster-box")
}

fn cg_dir(name: &str) -> PathBuf {
    cg_parent().join(name)
}

fn box_dir(name: &str) -> Result<PathBuf, String> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!("invalid sandbox name: {name}"));
    }
    Ok(boxes_dir().join(name))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            if !dp.exists() && fs::symlink_metadata(&dp).is_err() {
                let target = fs::read_link(&sp)?;
                let _ = symlink(target, &dp);
            }
        } else if ft.is_dir() {
            copy_dir_recursive(&sp, &dp)?;
        } else {
            let _ = fs::copy(&sp, &dp);
        }
    }
    Ok(())
}

fn ensure_init() -> Result<(), String> {
    fs::create_dir_all(boxes_dir()).map_err(|e| format!("mkdir boxes: {e}"))?;
    fs::create_dir_all(snaps_dir()).map_err(|e| format!("mkdir snapshots: {e}"))?;

    let _ = fs::write(cg_root().join("cgroup.subtree_control"), "+pids +memory +cpu\n");
    let _ = fs::create_dir_all(cg_parent());
    let _ = fs::write(cg_parent().join("cgroup.subtree_control"), "+pids +memory +cpu\n");

    let base = base_dir();
    if base.join(".ready").exists() {
        return Ok(());
    }
    for d in [
        "usr",
        "app",
        "etc",
        "etc/ssl/certs",
        "tmp",
        "var/tmp",
        "proc",
        "dev",
        "root",
        "home",
        "work",
    ] {
        fs::create_dir_all(base.join(d)).map_err(|e| format!("mkdir {d}: {e}"))?;
    }
    unsafe {
        chmod(cpath(&base.join("tmp")).as_ptr(), 0o1777);
        chmod(cpath(&base.join("var/tmp")).as_ptr(), 0o1777);
    }
    for (link, target) in [
        ("bin", "usr/bin"),
        ("sbin", "usr/sbin"),
        ("lib", "usr/lib"),
        ("lib64", "usr/lib"),
    ] {
        let lp = base.join(link);
        if fs::symlink_metadata(&lp).is_err() {
            let _ = symlink(target, &lp);
        }
    }
    let _ = fs::write(
        base.join("etc/passwd"),
        "root:x:0:0:root:/root:/bin/bash\nagent:x:1000:1000:Agent:/home:/bin/bash\n",
    );
    let _ = fs::write(base.join("etc/group"), "root:x:0:\nagent:x:1000:\n");
    let _ = fs::write(base.join("etc/nsswitch.conf"), "hosts: files dns\n");
    let _ = fs::write(base.join("etc/hosts"), "127.0.0.1 localhost\n");
    if Path::new("/etc/resolv.conf").exists() {
        let _ = fs::copy("/etc/resolv.conf", base.join("etc/resolv.conf"));
    }
    if Path::new("/etc/ssl/certs/ca-certificates.crt").exists() {
        let _ = fs::copy(
            "/etc/ssl/certs/ca-certificates.crt",
            base.join("etc/ssl/certs/ca-certificates.crt"),
        );
    }
    if Path::new("/etc/alternatives").exists() && !base.join("etc/alternatives").exists() {
        let _ = copy_dir_recursive(Path::new("/etc/alternatives"), &base.join("etc/alternatives"));
    }
    for (dev, minor) in [("null", 3), ("zero", 5), ("urandom", 9), ("random", 8)] {
        let dp = base.join("dev").join(dev);
        if !dp.exists() {
            unsafe {
                mknod(cpath(&dp).as_ptr(), S_IFCHR | 0o666, makedev(1, minor));
            }
        }
    }
    fs::write(base.join(".ready"), "ok\n").map_err(|e| format!("write .ready: {e}"))?;
    Ok(())
}

fn mount_overlay_direct(lowers: &[PathBuf], upper: &Path, work: &Path, merged: &Path) -> Result<(), String> {
    fs::create_dir_all(upper).map_err(|e| format!("mkdir upper: {e}"))?;
    fs::create_dir_all(work).map_err(|e| format!("mkdir work: {e}"))?;
    fs::create_dir_all(merged).map_err(|e| format!("mkdir merged: {e}"))?;

    let lower_str: String = lowers
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":");

    let src = cstr("overlay");
    let fstype = cstr("overlay");
    let dst = cpath(merged);

    // Try fast `-o volatile` first (avoids ext4::sync_all on umount)
    let opts_vol = cstr(&format!(
        "lowerdir={lower_str},upperdir={},workdir={},volatile",
        upper.display(),
        work.display()
    ));
    let rc = unsafe {
        mount(
            src.as_ptr(),
            dst.as_ptr(),
            fstype.as_ptr(),
            0,
            opts_vol.as_ptr() as *const core::ffi::c_void,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    // Fallback without volatile
    let opts = cstr(&format!(
        "lowerdir={lower_str},upperdir={},workdir={}",
        upper.display(),
        work.display()
    ));
    let rc2 = unsafe {
        mount(
            src.as_ptr(),
            dst.as_ptr(),
            fstype.as_ptr(),
            0,
            opts.as_ptr() as *const core::ffi::c_void,
        )
    };
    if rc2 == 0 {
        Ok(())
    } else {
        Err(format!("mount(overlay) failed: {}", io::Error::last_os_error()))
    }
}

fn umount_direct(path: &Path) {
    let p = cpath(path);
    unsafe {
        if umount2(p.as_ptr(), 0) != 0 {
            let _ = umount2(p.as_ptr(), MNT_DETACH);
        }
    }
}

fn write_meta(bdir: &Path, kv: &BTreeMap<String, String>) -> Result<(), String> {
    let mut s = String::new();
    for (k, v) in kv {
        s.push_str(k);
        s.push('=');
        s.push_str(v);
        s.push('\n');
    }
    fs::write(bdir.join("meta.kv"), s).map_err(|e| format!("write meta.kv: {e}"))
}

fn read_meta(bdir: &Path) -> Result<BTreeMap<String, String>, String> {
    let raw = fs::read_to_string(bdir.join("meta.kv"))
        .map_err(|e| format!("read meta.kv ({}): {e}", bdir.display()))?;
    let mut m = BTreeMap::new();
    for line in raw.lines() {
        if let Some((k, v)) = line.split_once('=') {
            m.insert(k.to_string(), v.to_string());
        }
    }
    Ok(m)
}

fn create_box(
    name: &str,
    lowers: Option<Vec<PathBuf>>,
    mem_mb: u64,
    pids_max: u64,
    cpu_pct: u64,
    seccomp: bool,
    policy_path: Option<&str>,
) -> Result<f64, String> {
    let t0 = Instant::now();
    ensure_init()?;
    let bdir = box_dir(name)?;
    if bdir.exists() {
        return Err(format!("sandbox '{name}' already exists"));
    }
    let lowers = lowers.unwrap_or_else(|| vec![base_dir()]);
    let upper = bdir.join("upper");
    let work = bdir.join("work");
    let merged = bdir.join("merged");
    fs::create_dir_all(&bdir).map_err(|e| format!("mkdir box: {e}"))?;
    mount_overlay_direct(&lowers, &upper, &work, &merged)?;

    let cg = cg_dir(name);
    let _ = fs::create_dir_all(&cg);
    let _ = fs::write(cg.join("pids.max"), format!("{pids_max}\n"));
    let _ = fs::write(cg.join("memory.max"), format!("{}\n", mem_mb * 1024 * 1024));
    if cpu_pct > 0 {
        let _ = fs::write(cg.join("cpu.max"), format!("{} 100000\n", cpu_pct * 1000));
    }

    let mut saved_policy = String::new();
    if let Some(pp) = policy_path {
        let dst = bdir.join("agent.policy");
        fs::copy(pp, &dst).map_err(|e| format!("copy policy: {e}"))?;
        saved_policy = dst.to_string_lossy().into_owned();
    }

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut meta = BTreeMap::new();
    meta.insert("name".into(), name.into());
    meta.insert("created_at".into(), now_s.to_string());
    meta.insert(
        "lowers".into(),
        lowers
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(":"),
    );
    meta.insert("mem_mb".into(), mem_mb.to_string());
    meta.insert("pids_max".into(), pids_max.to_string());
    meta.insert("cpu_pct".into(), cpu_pct.to_string());
    meta.insert("seccomp".into(), if seccomp { "1" } else { "0" }.into());
    meta.insert("policy_file".into(), saved_policy);
    meta.insert("create_ms".into(), format!("{elapsed_ms:.3}"));
    write_meta(&bdir, &meta)?;
    Ok(elapsed_ms)
}

fn kill_box(name: &str) -> f64 {
    let t0 = Instant::now();
    let cg = cg_dir(name);
    let procs = cg.join("cgroup.procs");
    if !procs.exists() {
        return 0.0;
    }
    let has_procs = || {
        fs::read_to_string(&procs)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    };
    if !has_procs() {
        return t0.elapsed().as_secs_f64() * 1000.0;
    }
    let kill_file = cg.join("cgroup.kill");
    if kill_file.exists() {
        let _ = fs::write(&kill_file, "1\n");
    } else if let Ok(txt) = fs::read_to_string(&procs) {
        for line in txt.lines() {
            if let Ok(pid) = line.trim().parse::<pid_t>() {
                unsafe {
                    kill(pid, 9);
                }
            }
        }
    }
    for i in 0..1000 {
        if !has_procs() {
            break;
        }
        if i > 0 && i % 15 == 0 && kill_file.exists() {
            let _ = fs::write(&kill_file, "1\n");
        }
        thread::sleep(Duration::from_millis(1));
    }
    t0.elapsed().as_secs_f64() * 1000.0
}

fn freeze_box(name: &str, freeze: bool) -> Result<f64, String> {
    let t0 = Instant::now();
    let cg = cg_dir(name);
    fs::write(cg.join("cgroup.freeze"), if freeze { "1\n" } else { "0\n" })
        .map_err(|e| format!("cgroup.freeze: {e}"))?;
    Ok(t0.elapsed().as_secs_f64() * 1000.0)
}

fn reset_box(name: &str) -> Result<f64, String> {
    let t0 = Instant::now();
    let bdir = box_dir(name)?;
    let meta = read_meta(&bdir)?;
    kill_box(name);
    let merged = bdir.join("merged");
    umount_direct(&merged);
    let _ = fs::remove_dir_all(bdir.join("upper"));
    let _ = fs::remove_dir_all(bdir.join("work"));
    let lowers: Vec<PathBuf> = meta
        .get("lowers")
        .map(|s| s.split(':').filter(|x| !x.is_empty()).map(PathBuf::from).collect())
        .unwrap_or_else(|| vec![base_dir()]);
    mount_overlay_direct(&lowers, &bdir.join("upper"), &bdir.join("work"), &merged)?;
    Ok(t0.elapsed().as_secs_f64() * 1000.0)
}

fn snapshot_box(name: &str, snap: &str) -> Result<f64, String> {
    let t0 = Instant::now();
    let bdir = box_dir(name)?;
    let mut meta = read_meta(&bdir)?;
    let sdir = snaps_dir().join(snap);
    if sdir.exists() {
        return Err(format!("snapshot '{snap}' already exists"));
    }
    kill_box(name);
    let merged = bdir.join("merged");
    umount_direct(&merged);
    fs::create_dir_all(&sdir).map_err(|e| format!("mkdir snap: {e}"))?;
    let layer = sdir.join("layer");
    fs::rename(bdir.join("upper"), &layer).map_err(|e| format!("rename upper->layer: {e}"))?;
    let _ = fs::remove_dir_all(bdir.join("work"));

    let mut new_lowers = vec![layer];
    if let Some(old) = meta.get("lowers") {
        for p in old.split(':').filter(|x| !x.is_empty()) {
            new_lowers.push(PathBuf::from(p));
        }
    }
    let lowers_str = new_lowers
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":");
    meta.insert("lowers".into(), lowers_str.clone());
    write_meta(&bdir, &meta)?;

    let mut smeta = BTreeMap::new();
    smeta.insert("snapshot".into(), snap.into());
    smeta.insert("source_box".into(), name.into());
    smeta.insert("lowers".into(), lowers_str);
    write_meta(&sdir, &smeta)?;

    mount_overlay_direct(&new_lowers, &bdir.join("upper"), &bdir.join("work"), &merged)?;
    Ok(t0.elapsed().as_secs_f64() * 1000.0)
}

fn fork_snapshot(snap: &str, new_name: &str, mem_mb: u64, pids_max: u64) -> Result<f64, String> {
    let sdir = snaps_dir().join(snap);
    let smeta = read_meta(&sdir)?;
    let lowers: Vec<PathBuf> = smeta
        .get("lowers")
        .ok_or_else(|| format!("snapshot '{snap}' missing lowers"))?
        .split(':')
        .filter(|x| !x.is_empty())
        .map(PathBuf::from)
        .collect();
    create_box(new_name, Some(lowers), mem_mb, pids_max, 0, true, None)
}

fn rm_box(name: &str) -> Result<(), String> {
    let bdir = box_dir(name)?;
    kill_box(name);
    umount_direct(&bdir.join("merged"));
    let _ = fs::remove_dir(cg_dir(name));
    let _ = fs::remove_dir_all(&bdir);
    Ok(())
}

#[cfg(target_arch = "riscv64")]
const BLOCKED_SYSCALLS: &[u32] = &[
    142, // reboot
    104, // kexec_load
    105, // init_module
    273, // finit_module
    106, // delete_module
    224, // swapon
    225, // swapoff
    40,  // mount
    39,  // umount2
    430, // fsopen
    431, // fsconfig
    432, // fsmount
    429, // move_mount
    428, // open_tree
];

#[cfg(target_arch = "x86_64")]
const BLOCKED_SYSCALLS: &[u32] = &[
    169, // reboot
    246, // kexec_load
    175, // init_module
    313, // finit_module
    176, // delete_module
    167, // swapon
    168, // swapoff
    165, // mount
    166, // umount2
    430, // fsopen
    431, // fsconfig
    432, // fsmount
    429, // move_mount
    428, // open_tree
];

#[cfg(not(any(target_arch = "riscv64", target_arch = "x86_64")))]
const BLOCKED_SYSCALLS: &[u32] = &[];

fn install_seccomp() {
    if BLOCKED_SYSCALLS.is_empty() {
        return;
    }
    // BPF_LD | BPF_W | BPF_ABS = 0x20, offset 0 (seccomp_data.nr)
    // BPF_JMP | BPF_JEQ | BPF_K = 0x15
    // BPF_RET | BPF_K = 0x06
    // SECCOMP_RET_ERRNO | EPERM(1) = 0x0005_0001
    // SECCOMP_RET_ALLOW = 0x7fff_0000
    let mut filter = Vec::with_capacity(BLOCKED_SYSCALLS.len() * 2 + 2);
    filter.push(SockFilter { code: 0x20, jt: 0, jf: 0, k: 0 });
    for &nr in BLOCKED_SYSCALLS {
        filter.push(SockFilter { code: 0x15, jt: 0, jf: 1, k: nr });
        filter.push(SockFilter { code: 0x06, jt: 0, jf: 0, k: 0x0005_0001 });
    }
    filter.push(SockFilter { code: 0x06, jt: 0, jf: 0, k: 0x7fff_0000 });
    let prog = SockFprog {
        len: filter.len() as u16,
        filter: filter.as_ptr(),
    };
    unsafe {
        if prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            _exit(124);
        }
        if prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog as *const _ as c_ulong, 0, 0) != 0 {
            _exit(123);
        }
    }
}

fn bind_ro(src: &str, dst: &Path) {
    let _ = fs::create_dir_all(dst);
    let s = cstr(src);
    let d = cpath(dst);
    unsafe {
        if mount(s.as_ptr(), d.as_ptr(), core::ptr::null(), MS_BIND | MS_REC, core::ptr::null()) != 0 {
            _exit(122);
        }
        let _ = mount(
            core::ptr::null(),
            d.as_ptr(),
            core::ptr::null(),
            MS_BIND | MS_REMOUNT | MS_RDONLY | MS_NOSUID | MS_NODEV,
            core::ptr::null(),
        );
    }
}

fn exec_box(name: &str, workdir: &str, bind_dsh: bool, cmd: &[String]) -> Result<i32, String> {
    let bdir = box_dir(name)?;
    let meta = read_meta(&bdir)?;
    let merged = bdir.join("merged");
    let seccomp = meta.get("seccomp").map(|v| v != "0").unwrap_or(true);
    let policy_bytes: Vec<u8> = meta
        .get("policy_file")
        .filter(|p| !p.is_empty())
        .and_then(|p| fs::read(p).ok())
        .unwrap_or_default();

    let cg = cg_dir(name);
    let c_args: Vec<CString> = cmd.iter().map(|s| cstr(s)).collect();
    let mut ptrs: Vec<*const c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
    ptrs.push(core::ptr::null());

    // Fork a runner child so parent process stays outside unshared namespaces (critical for `bench`!)
    let runner = unsafe { fork() };
    if runner < 0 {
        return Err(format!("fork runner failed: {}", io::Error::last_os_error()));
    }
    if runner == 0 {
        let _ = fs::write(cg.join("cgroup.procs"), format!("{}\n", unsafe { getpid() }));
        if unsafe { unshare(CLONE_NEWPID | CLONE_NEWNS | CLONE_NEWUTS | CLONE_NEWIPC) } != 0 {
            unsafe { _exit(121) };
        }
        let pid1 = unsafe { fork() };
        if pid1 < 0 {
            unsafe { _exit(120) };
        }
        if pid1 == 0 {
            let hn = cstr(name);
            unsafe {
                sethostname(hn.as_ptr(), name.len());
                mount(
                    core::ptr::null(),
                    cstr("/").as_ptr(),
                    core::ptr::null(),
                    MS_REC | MS_PRIVATE,
                    core::ptr::null(),
                );
            }
            bind_ro("/usr", &merged.join("usr"));
            if bind_dsh && Path::new("/tmp/asterinas-dsh-runtime").exists() {
                bind_ro("/tmp/asterinas-dsh-runtime", &merged.join("app"));
            }
            let _ = fs::create_dir_all(merged.join("proc"));
            if unsafe { chroot(cpath(&merged).as_ptr()) } != 0 {
                unsafe { _exit(119) };
            }
            if unsafe { chdir(cstr(workdir).as_ptr()) } != 0 {
                let _ = unsafe { chdir(cstr("/").as_ptr()) };
            }
            unsafe {
                mount(
                    cstr("proc").as_ptr(),
                    cstr("/proc").as_ptr(),
                    cstr("proc").as_ptr(),
                    MS_NOSUID | MS_NOEXEC | MS_NODEV,
                    core::ptr::null(),
                );
            }
            if !policy_bytes.is_empty() {
                unsafe {
                    prctl(
                        PR_ASTER_AGENT_POLICY,
                        policy_bytes.as_ptr() as c_ulong,
                        policy_bytes.len() as c_ulong,
                        0,
                        0,
                    );
                }
            }
            if seccomp {
                install_seccomp();
            }
            // Clean env: never leak host API keys
            for (k, _) in env::vars() {
                if !matches!(k.as_str(), "TERM" | "LANG") {
                    env::remove_var(&k);
                }
            }
            env::set_var("PATH", "/app/bin:/usr/local/bin:/usr/bin:/bin");
            env::set_var("HOME", "/root");
            env::set_var("ASTER_BOX_NAME", name);
            unsafe {
                execvp(ptrs[0], ptrs.as_ptr());
                _exit(127);
            }
        }
        let mut st: c_int = 0;
        unsafe {
            while waitpid(pid1, &mut st, 0) < 0 {
                if io::Error::last_os_error().raw_os_error() == Some(4) {
                    continue;
                }
                _exit(118);
            }
            if (st & 0x7f) == 0 {
                _exit((st >> 8) & 0xff);
            }
            _exit(128 + (st & 0x7f));
        }
    }

    let mut st: c_int = 0;
    unsafe {
        while waitpid(runner, &mut st, 0) < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(4) {
                continue;
            }
            return Err("waitpid runner failed".into());
        }
    }
    if (st & 0x7f) == 0 {
        Ok((st >> 8) & 0xff)
    } else {
        Ok(128 + (st & 0x7f))
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn run_bench(iters: usize) -> Result<(), String> {
    ensure_init()?;
    let mut create_ms = Vec::with_capacity(iters);
    let mut exec_ms = Vec::with_capacity(iters);
    let mut reset_ms = Vec::with_capacity(iters);
    let mut snap_ms = Vec::with_capacity(iters);
    let mut fork_ms = Vec::with_capacity(iters);

    for i in 0..iters {
        let name = format!("rsbench-{i}");
        let snap = format!("rssnap-{i}");
        let fork_name = format!("rsfork-{i}");
        let _ = rm_box(&name);
        let _ = rm_box(&fork_name);
        let _ = fs::remove_dir_all(snaps_dir().join(&snap));

        let c_ms = create_box(&name, None, 256, 32, 0, true, None)?;
        create_ms.push(c_ms);

        let te = Instant::now();
        let rc = exec_box(&name, "/work", false, &["/bin/true".into()])?;
        if rc != 0 {
            return Err(format!("exec /bin/true failed rc={rc}"));
        }
        exec_ms.push(te.elapsed().as_secs_f64() * 1000.0);

        let s_ms = snapshot_box(&name, &snap)?;
        snap_ms.push(s_ms);

        let f_ms = fork_snapshot(&snap, &fork_name, 256, 32)?;
        fork_ms.push(f_ms);

        let r_ms = reset_box(&name)?;
        reset_ms.push(r_ms);

        let _ = rm_box(&fork_name);
        let _ = rm_box(&name);
        let _ = fs::remove_dir_all(snaps_dir().join(&snap));
    }

    create_ms.sort_by(|a, b| a.total_cmp(b));
    exec_ms.sort_by(|a, b| a.total_cmp(b));
    snap_ms.sort_by(|a, b| a.total_cmp(b));
    fork_ms.sort_by(|a, b| a.total_cmp(b));
    reset_ms.sort_by(|a, b| a.total_cmp(b));

    println!(
        "{{\"engine\":\"aster-box-rs\",\"iters\":{iters},\"cold_create_p50_ms\":{:.3},\"cold_create_min_ms\":{:.3},\"cold_create_p95_ms\":{:.3},\"exec_true_p50_ms\":{:.3},\"snapshot_p50_ms\":{:.3},\"cow_fork_p50_ms\":{:.3},\"reset_p50_ms\":{:.3}}}",
        percentile(&create_ms, 0.50),
        create_ms[0],
        percentile(&create_ms, 0.95),
        percentile(&exec_ms, 0.50),
        percentile(&snap_ms, 0.50),
        percentile(&fork_ms, 0.50),
        percentile(&reset_ms, 0.50),
    );
    Ok(())
}

fn list_boxes() -> Result<(), String> {
    ensure_init()?;
    print!("[");
    let mut first = true;
    if let Ok(rd) = fs::read_dir(boxes_dir()) {
        for ent in rd.flatten() {
            if let Ok(meta) = read_meta(&ent.path()) {
                let name = meta.get("name").cloned().unwrap_or_default();
                let cg = cg_dir(&name);
                let pids = fs::read_to_string(cg.join("pids.current"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                if !first {
                    print!(",");
                }
                first = false;
                print!(
                    "{{\"name\":\"{name}\",\"pids_current\":{pids},\"create_ms\":{}}}",
                    meta.get("create_ms").map(|s| s.as_str()).unwrap_or("0")
                );
            }
        }
    }
    println!("]");
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: aster-box-rs <init|new|exec|snapshot|fork|reset|freeze|thaw|kill|rm|ls|bench> ...");
        return ExitCode::from(2);
    }
    let res: Result<i32, String> = match args[1].as_str() {
        "init" => ensure_init().map(|_| {
            println!("aster-box-rs initialized at {}", state_dir().display());
            0
        }),
        "new" => {
            if args.len() < 3 {
                Err("new requires <name>".into())
            } else {
                let name = &args[2];
                let mut mem = 512u64;
                let mut pids = 64u64;
                let mut cpu = 0u64;
                let mut seccomp = true;
                let mut policy: Option<String> = None;
                let mut i = 3;
                while i < args.len() {
                    match args[i].as_str() {
                        "--mem" if i + 1 < args.len() => { mem = args[i + 1].parse().unwrap_or(512); i += 2; }
                        "--pids" if i + 1 < args.len() => { pids = args[i + 1].parse().unwrap_or(64); i += 2; }
                        "--cpu" if i + 1 < args.len() => { cpu = args[i + 1].parse().unwrap_or(0); i += 2; }
                        "--policy" if i + 1 < args.len() => { policy = Some(args[i + 1].clone()); i += 2; }
                        "--no-seccomp" => { seccomp = false; i += 1; }
                        _ => i += 1,
                    }
                }
                create_box(name, None, mem, pids, cpu, seccomp, policy.as_deref()).map(|ms| {
                    println!("{{\"name\":\"{name}\",\"create_ms\":{ms:.3}}}");
                    0
                })
            }
        }
        "exec" => {
            if args.len() < 4 {
                Err("exec requires <name> [--workdir DIR] [--bind-dsh] [--] <cmd...>".into())
            } else {
                let name = &args[2];
                let mut workdir = "/work".to_string();
                let mut bind_dsh = false;
                let mut i = 3;
                while i < args.len() {
                    match args[i].as_str() {
                        "--workdir" if i + 1 < args.len() => { workdir = args[i + 1].clone(); i += 2; }
                        "--bind-dsh" => { bind_dsh = true; i += 1; }
                        "--" => { i += 1; break; }
                        _ => break,
                    }
                }
                if i >= args.len() {
                    Err("exec requires a command".into())
                } else {
                    exec_box(name, &workdir, bind_dsh, &args[i..])
                }
            }
        }
        "snapshot" => {
            if args.len() < 4 {
                Err("snapshot requires <name> <snap>".into())
            } else {
                snapshot_box(&args[2], &args[3]).map(|ms| {
                    println!("{{\"snapshot\":\"{}\",\"elapsed_ms\":{ms:.3}}}", args[3]);
                    0
                })
            }
        }
        "fork" => {
            if args.len() < 4 {
                Err("fork requires <snap> <new_name>".into())
            } else {
                fork_snapshot(&args[2], &args[3], 512, 64).map(|ms| {
                    println!("{{\"name\":\"{}\",\"create_ms\":{ms:.3}}}", args[3]);
                    0
                })
            }
        }
        "reset" => {
            if args.len() < 3 {
                Err("reset requires <name>".into())
            } else {
                reset_box(&args[2]).map(|ms| {
                    println!("{{\"name\":\"{}\",\"reset_ms\":{ms:.3}}}", args[2]);
                    0
                })
            }
        }
        "freeze" => {
            if args.len() < 3 { Err("freeze requires <name>".into()) } else {
                freeze_box(&args[2], true).map(|ms| { println!("{{\"name\":\"{}\",\"frozen\":true,\"ms\":{ms:.3}}}", args[2]); 0 })
            }
        }
        "thaw" => {
            if args.len() < 3 { Err("thaw requires <name>".into()) } else {
                freeze_box(&args[2], false).map(|ms| { println!("{{\"name\":\"{}\",\"frozen\":false,\"ms\":{ms:.3}}}", args[2]); 0 })
            }
        }
        "kill" => {
            if args.len() < 3 { Err("kill requires <name>".into()) } else {
                let ms = kill_box(&args[2]);
                println!("{{\"name\":\"{}\",\"kill_ms\":{ms:.3}}}", args[2]);
                Ok(0)
            }
        }
        "rm" => {
            if args.len() < 3 { Err("rm requires <name>".into()) } else {
                rm_box(&args[2]).map(|_| { println!("{{\"removed\":\"{}\"}}", args[2]); 0 })
            }
        }
        "ls" => list_boxes().map(|_| 0),
        "bench" => {
            let n = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(10);
            run_bench(n).map(|_| 0)
        }
        other => Err(format!("unknown subcommand: {other}")),
    };

    match res {
        Ok(code) => ExitCode::from(code as u8),
        Err(e) => {
            eprintln!("aster-box-rs error: {e}");
            ExitCode::from(1)
        }
    }
}
