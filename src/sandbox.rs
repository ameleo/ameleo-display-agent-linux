// SPDX-License-Identifier: GPL-3.0-only

//! The lock down of a process that parses what the client sends (the
//! camera decoder), once it has opened all it needs:
//!
//! - **Resources.** At most 1 GiB of address space, no new process, no new
//!   file descriptor beyond the ones open, no file written, no core dump.
//! - **No new privileges** (`PR_SET_NO_NEW_PRIVS`): no set-user-id program
//!   would gain any.
//! - **Landlock.** No file system access at all, no TCP, no signals nor
//!   abstract sockets outside the process; as much of it as the kernel
//!   supports.
//! - **seccomp.** Only the system calls of memory, of reading and writing
//!   the descriptors it has, of time and of exiting: any other kills the
//!   process. On x86_64 only; elsewhere, the rest still holds.

use anyhow::{Context, Result};

/// The address space a locked process may use.
const ADDRESS_SPACE: u64 = 1 << 30;

pub fn lock_down() -> Result<()> {
    limit_resources()?;
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error()).context("no_new_privs");
    }
    landlock()?;
    seccomp()
}

fn limit_resources() -> Result<()> {
    // The descriptors open now: 0 to 3, and whatever the libraries opened.
    let open = std::fs::read_dir("/proc/self/fd")
        .map(|d| d.count() as u64)
        .unwrap_or(8);
    for (resource, limit) in [
        (libc::RLIMIT_AS, ADDRESS_SPACE),
        (libc::RLIMIT_NPROC, 0),
        (libc::RLIMIT_FSIZE, 0),
        (libc::RLIMIT_CORE, 0),
        (libc::RLIMIT_NOFILE, open.max(4)),
    ] {
        let lim = libc::rlimit {
            rlim_cur: limit,
            rlim_max: limit,
        };
        if unsafe { libc::setrlimit(resource, &lim) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("resource limit {resource}"));
        }
    }
    Ok(())
}

fn landlock() -> Result<()> {
    use landlock::{ABI, Access, AccessFs, AccessNet, Ruleset, RulesetAttr, RulesetStatus, Scope};
    let abi = ABI::V6;
    let status = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))?
        .handle_access(AccessNet::from_all(abi))?
        .scope(Scope::from_all(abi))?
        .create()?
        .restrict_self()?;
    match status.ruleset {
        RulesetStatus::FullyEnforced => {}
        RulesetStatus::PartiallyEnforced => {
            tracing::debug!("Landlock partly enforced by this kernel")
        }
        RulesetStatus::NotEnforced => {
            tracing::warn!("no Landlock in this kernel: seccomp and the limits only")
        }
    }
    Ok(())
}

#[cfg(target_arch = "x86_64")]
fn seccomp() -> Result<()> {
    // linux/audit.h: AUDIT_ARCH_X86_64.
    const ARCH: u32 = 0xC000_003E;
    // linux/filter.h opcodes.
    const LD_W_ABS: u16 = 0x20;
    const JEQ_K: u16 = 0x15;
    const RET_K: u16 = 0x06;
    // struct seccomp_data: nr, then arch.
    const NR: u32 = 0;
    const ARCH_OFFSET: u32 = 4;
    const ALLOWED: &[libc::c_long] = &[
        libc::SYS_read,
        libc::SYS_readv,
        libc::SYS_write,
        libc::SYS_writev,
        libc::SYS_close,
        libc::SYS_lseek,
        libc::SYS_fstat,
        libc::SYS_newfstatat,
        libc::SYS_mmap,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_mprotect,
        libc::SYS_madvise,
        libc::SYS_brk,
        libc::SYS_futex,
        libc::SYS_sched_yield,
        libc::SYS_clock_gettime,
        libc::SYS_gettimeofday,
        libc::SYS_clock_nanosleep,
        libc::SYS_nanosleep,
        libc::SYS_getrandom,
        libc::SYS_rt_sigreturn,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigaction,
        libc::SYS_sigaltstack,
        // A panic aborts: raise(SIGABRT).
        libc::SYS_getpid,
        libc::SYS_gettid,
        libc::SYS_tgkill,
        libc::SYS_exit,
        libc::SYS_exit_group,
    ];
    let stmt = |code, k| libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    };
    let kill = libc::SECCOMP_RET_KILL_PROCESS;
    let mut filter = vec![
        stmt(LD_W_ABS, ARCH_OFFSET),
        libc::sock_filter {
            code: JEQ_K,
            jt: 1,
            jf: 0,
            k: ARCH,
        },
        stmt(RET_K, kill),
        stmt(LD_W_ABS, NR),
    ];
    let n = ALLOWED.len();
    for (i, nr) in ALLOWED.iter().enumerate() {
        filter.push(libc::sock_filter {
            code: JEQ_K,
            // Over the other tests and the kill, to the allow.
            jt: (n - i) as u8,
            jf: 0,
            k: *nr as u32,
        });
    }
    filter.push(stmt(RET_K, kill));
    filter.push(stmt(RET_K, libc::SECCOMP_RET_ALLOW));
    let prog = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    let res = unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &raw const prog,
            0,
            0,
        )
    };
    if res != 0 {
        return Err(std::io::Error::last_os_error()).context("seccomp");
    }
    Ok(())
}

#[cfg(not(target_arch = "x86_64"))]
fn seccomp() -> Result<()> {
    tracing::debug!("no seccomp filter on this architecture");
    Ok(())
}
