//! The worker's priority and core (a stand-in child process, never FlightForge).
#[cfg(target_os = "linux")]
use super::*;

#[cfg(target_os = "linux")]
#[test]
fn a_child_starts_at_the_lowest_priority_on_one_core() {
    let mut c = std::process::Command::new("sh");
    c.args([
        "-c",
        "cat /proc/self/stat; grep Cpus_allowed_list /proc/self/status",
    ]);
    apply(&mut c);
    let out = String::from_utf8(c.output().unwrap().stdout).unwrap();
    // /proc/self/stat field 19 is the nice value (after the command in parentheses).
    let after = &out[out.find(')').unwrap() + 2..];
    let nice: i32 = after.split_whitespace().nth(16).unwrap().parse().unwrap();
    assert_eq!(nice, NICE, "{out}");
    let allowed = out
        .lines()
        .find(|l| l.starts_with("Cpus_allowed_list"))
        .unwrap();
    let cpu = worker_cpu().unwrap();
    assert_eq!(
        allowed.split_whitespace().nth(1).unwrap(),
        cpu.to_string(),
        "{allowed}"
    );
}
