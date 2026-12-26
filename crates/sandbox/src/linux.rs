use crate::{Error, Policy};
use landlock::{
    ABI, Access, AccessFs, BitFlags, CompatLevel, Compatible, PathBeneath, Ruleset, RulesetAttr,
    RulesetCreated, RulesetCreatedAttr, RulesetStatus, Scope,
};
use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

#[cfg(target_arch = "x86_64")]
const ARCH: u32 = 0xc000_003e;

#[cfg(target_arch = "aarch64")]
const ARCH: u32 = 0xc000_00b7;

fn ruleset() -> Result<(ABI, RulesetCreated), Error> {
    // SAFETY: LANDLOCK_CREATE_RULESET_VERSION takes a null attribute pointer and zero size.
    let version = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, 0usize, 0usize, 1u32) };
    if version < 0 {
        return Err(format!("Landlock ABI query: {}", io::Error::last_os_error()).into());
    }

    if version < 3 {
        return Err(format!("unsupported Landlock ABI {version}, need at least 3").into());
    }

    let abi = ABI::from(version.min(ABI::V10 as i64) as i32);
    let mut rules = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(abi))?;
    if abi >= ABI::V6 {
        rules = rules.scope(Scope::from_all(abi))?;
    }

    Ok((abi, rules.create()?))
}

pub fn available() -> Result<(), String> {
    ruleset().map_err(|e| e.to_string())?;
    let filter = filter(false);
    let mut probe = Command::new("/bin/true");
    // SAFETY: the child only calls prctl with a precomputed filter before exec.
    unsafe { probe.pre_exec(move || install(&filter)) };
    let status = probe.status().map_err(|e| format!("seccomp probe: {e}"))?;
    if !status.success() {
        return Err(format!("seccomp probe: {status}"));
    }

    Ok(())
}

fn open_path(path: &Path) -> io::Result<File> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    // struct open_how, with RESOLVE_NO_SYMLINKS across the entire path.
    let how = [(libc::O_PATH | libc::O_CLOEXEC) as u64, 0, 0x04];
    // SAFETY: name is terminated and how is three initialized u64 fields.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            libc::AT_FDCWD,
            name.as_ptr(),
            how.as_ptr(),
            std::mem::size_of_val(&how),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: openat2 returned a newly owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

fn grant(
    mut rules: RulesetCreated,
    policy: &Policy,
    abi: ABI,
    path: &Path,
    mut access: BitFlags<AccessFs>,
    file: File,
) -> Result<RulesetCreated, Error> {
    if policy.deny.iter().any(|deny| path.starts_with(deny)) {
        return Ok(rules);
    }

    if policy.read_only.iter().any(|limit| path.starts_with(limit)) {
        access &= AccessFs::from_read(abi);
    }

    let directory = file.metadata()?.is_dir();
    if !directory {
        access &= AccessFs::from_file(abi);
    }

    let deny_below = policy.deny.iter().any(|deny| deny.starts_with(path));
    let read_only_below = access.contains(AccessFs::WriteFile)
        && policy.read_only.iter().any(|limit| limit.starts_with(path));
    if !directory || !(deny_below || read_only_below) {
        return Ok(rules.add_rule(PathBeneath::new(file, access))?);
    }

    let whole = if deny_below {
        AccessFs::ReadDir.into()
    } else {
        access & AccessFs::from_read(abi)
    };
    rules = rules.add_rule(PathBeneath::new(&file, whole))?;

    for entry in fs::read_dir(format!("/proc/self/fd/{}", file.as_raw_fd()))? {
        let child = path.join(entry?.file_name());
        if policy.deny.contains(&child) {
            continue;
        }

        match open_path(&child) {
            Ok(handle) => rules = grant(rules, policy, abi, &child, access, handle)?,
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ELOOP)) => {}
            Err(e) => return Err(format!("open {}: {e}", child.display()).into()),
        }
    }

    Ok(rules)
}

pub(crate) fn prepare(policy: &Policy, program: &OsStr) -> Result<Command, Error> {
    // SAFETY: close_range with CLOSE_RANGE_CLOEXEC preserves stdio and marks all other descriptors.
    if unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 4u32) } < 0 {
        return Err(io::Error::last_os_error().into());
    }

    let (abi, mut rules) = ruleset()?;
    let read = AccessFs::from_read(abi);
    let mut write = AccessFs::from_all(abi);
    write.remove(
        AccessFs::ResolveUnix | AccessFs::MakeChar | AccessFs::MakeBlock | AccessFs::IoctlDev,
    );
    let system = [
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib32",
        "/lib64",
        "/libx32",
        "/etc",
        "/opt",
        "/nix",
        "/run/current-system",
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/random",
        "/dev/urandom",
        "/dev/tty",
    ];
    for name in system {
        let path = match fs::canonicalize(name) {
            Ok(path) => path,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        if policy
            .deny
            .iter()
            .any(|deny| Path::new(name).starts_with(deny))
        {
            continue;
        }

        let access = if name == "/dev/null" {
            read | AccessFs::WriteFile
        } else {
            read
        };
        rules = grant(rules, policy, abi, &path, access, open_path(&path)?)?;
    }

    for (paths, access) in [(&policy.read, read), (&policy.write, write)] {
        for path in paths {
            if policy.deny.iter().any(|deny| path.starts_with(deny)) {
                continue;
            }

            let file = match open_path(path) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("open {}: {e}", path.display()).into()),
            };
            rules = grant(rules, policy, abi, path, access, file)?;
        }
    }

    let status = rules.restrict_self()?;
    if status.ruleset != RulesetStatus::FullyEnforced || !status.no_new_privs {
        return Err("Landlock not fully enforced".into());
    }

    install(&filter(policy.network))?;
    Ok(Command::new(program))
}

fn instruction(code: u16, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

fn filter(network: bool) -> Vec<libc::sock_filter> {
    const LOAD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    const EQ: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    const RET: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
    let kill = instruction(RET, libc::SECCOMP_RET_KILL_PROCESS, 0, 0);
    let deny = instruction(RET, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32, 0, 0);
    let allow = instruction(RET, libc::SECCOMP_RET_ALLOW, 0, 0);
    let mut code = vec![
        instruction(LOAD, 4, 0, 0),
        instruction(EQ, ARCH, 1, 0),
        kill,
        instruction(LOAD, 0, 0, 0),
    ];
    #[cfg(target_arch = "x86_64")]
    code.extend([
        instruction(
            (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16,
            0x4000_0000,
            0,
            1,
        ),
        kill,
    ]);

    for nr in [
        libc::SYS_io_uring_setup,
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_pidfd_getfd,
        libc::SYS_open_by_handle_at,
    ] {
        code.extend([instruction(EQ, nr as u32, 0, 1), deny]);
    }

    // seccomp_data.args[0], low 32 bits on both supported little-endian architectures.
    code.extend([
        instruction(EQ, libc::SYS_socketpair as u32, 0, 4),
        instruction(LOAD, 16, 0, 0),
        instruction(EQ, libc::AF_UNIX as u32, 1, 0),
        deny,
        allow,
    ]);
    code.extend([instruction(EQ, libc::SYS_socket as u32, 1, 0), allow]);
    if network {
        code.extend([
            instruction(LOAD, 16, 0, 0),
            instruction(EQ, libc::AF_INET as u32, 2, 0),
            instruction(EQ, libc::AF_INET6 as u32, 1, 0),
        ]);
    }

    code.extend([deny, allow]);
    code
}

fn install(code: &[libc::sock_filter]) -> io::Result<()> {
    let program = libc::sock_fprog {
        len: code.len() as u16,
        filter: code.as_ptr().cast_mut(),
    };
    // SAFETY: both prctl calls have the specified arguments and the filter lives through installation.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1usize, 0usize, 0usize, 0usize) < 0
            || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) < 0
        {
            return Err(io::Error::last_os_error());
        }
    }

    Ok(())
}
