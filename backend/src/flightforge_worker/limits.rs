//! The worker's share of the computer (docs/flightforge-worker.md, "One core,
//! lowest priority"): FlightForge and everything it starts (OpenRocket's Java)
//! run at the lowest priority (nice 19) on one core, the station's last
//! allowed one, so the station's own threads (telemetry ingress, the command
//! path, the WebSocket) keep the other cores and win any contest for that
//! one. `system.allow` never offers more than one core either.

/// The nice value the worker runs at (the lowest priority).
pub(crate) const NICE: i32 = 19;

/// The one CPU the worker is held to: the station's last allowed CPU (None
/// where affinity is not known or not Linux).
#[cfg(target_os = "linux")]
pub(crate) fn worker_cpu() -> Option<usize> {
    // SAFETY: a zeroed cpu_set_t is a valid empty set; sched_getaffinity fills it.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return None;
        }
        (0..libc::CPU_SETSIZE as usize)
            .rev()
            .find(|c| libc::CPU_ISSET(*c, &set))
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn worker_cpu() -> Option<usize> {
    None
}

/// Applies the priority and the one core to a command before it starts.
pub(crate) fn apply(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let cpu = worker_cpu();
        // SAFETY: the closure runs in the child between fork and exec and only
        // makes async-signal-safe system calls; failures leave the defaults.
        unsafe {
            command.pre_exec(move || {
                libc::setpriority(libc::PRIO_PROCESS, 0, NICE);
                #[cfg(target_os = "linux")]
                if let Some(c) = cpu {
                    let mut set: libc::cpu_set_t = std::mem::zeroed();
                    libc::CPU_SET(c, &mut set);
                    libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
                }
                #[cfg(not(target_os = "linux"))]
                let _ = cpu;
                Ok(())
            });
        }
    }
}

#[cfg(test)]
#[path = "limits_tests.rs"]
mod tests;
