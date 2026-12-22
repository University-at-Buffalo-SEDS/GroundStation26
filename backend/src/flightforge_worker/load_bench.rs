//! The station's responsiveness while a busy worker runs (docs/flightforge-worker.md,
//! "One core, lowest priority"). Run by hand:
//! `cargo test -p groundstation_backend load_bench -- --ignored --nocapture`.
//!
//! The bench holds itself to 4 CPUs (a Raspberry Pi's), then measures, with no
//! load, with 4 busy processes as an uncapped worker would run them (normal
//! priority, every core), and with the same 4 started through
//! `limits::apply` (nice 19, one core):
//! - **ingress**: a reader thread's sample reaching an async task (tokio mpsc),
//!   as telemetry from the radio thread does;
//! - **timer**: an async task's 1 ms sleep, late by how much (the command
//!   path's and the WebSocket's tasks run on the same runtime);
//! - **broadcast**: a value reaching four async subscribers (tokio broadcast,
//!   as the WebSocket fan-out).
//!
//! The busy processes are `sh` loops, never FlightForge.
#![cfg(target_os = "linux")]
use std::process::{Child, Command};
use std::time::{Duration, Instant};

fn pin_to_four() {
    // SAFETY: a zeroed cpu_set_t is a valid empty set.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        for c in 0..4 {
            libc::CPU_SET(c, &mut set);
        }
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

fn busy(n: usize, capped: bool) -> Vec<Child> {
    (0..n)
        .map(|_| {
            let mut c = Command::new("sh");
            c.args(["-c", "while :; do :; done"]);
            if capped {
                super::limits::apply(&mut c);
            }
            c.spawn().expect("start a busy loop")
        })
        .collect()
}

fn stats(mut v: Vec<f64>) -> (f64, f64, f64) {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let at = |q: f64| v[((v.len() - 1) as f64 * q) as usize];
    (at(0.5), at(0.99), *v.last().unwrap())
}

fn measure() -> [(f64, f64, f64); 3] {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        // Ingress: a plain thread sends its send time every 2 ms.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Instant>();
        let sender = std::thread::spawn(move || {
            for _ in 0..1500 {
                if tx.send(Instant::now()).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let mut ingress = Vec::new();
        while let Some(t) = rx.recv().await {
            ingress.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        sender.join().unwrap();
        // Timer lateness.
        let mut timer = Vec::new();
        for _ in 0..1500 {
            let t = Instant::now();
            tokio::time::sleep(Duration::from_millis(1)).await;
            timer.push((t.elapsed().as_secs_f64() * 1000.0 - 1.0).max(0.0));
        }
        // Broadcast to four subscribers: the slowest delivery each time.
        let (btx, _) = tokio::sync::broadcast::channel::<Instant>(64);
        let (dtx, mut drx) = tokio::sync::mpsc::unbounded_channel::<f64>();
        for _ in 0..4 {
            let mut rx = btx.subscribe();
            let dtx = dtx.clone();
            tokio::spawn(async move {
                while let Ok(t) = rx.recv().await {
                    let _ = dtx.send(t.elapsed().as_secs_f64() * 1000.0);
                }
            });
        }
        let mut broadcast = Vec::new();
        for _ in 0..1000 {
            btx.send(Instant::now()).unwrap();
            let mut worst = 0.0f64;
            for _ in 0..4 {
                worst = worst.max(drx.recv().await.unwrap());
            }
            broadcast.push(worst);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        [stats(ingress), stats(timer), stats(broadcast)]
    })
}

#[test]
#[ignore = "a timing bench, run by hand"]
fn load_bench() {
    pin_to_four();
    let mut lines = Vec::new();
    for (name, load) in [
        ("no load", None),
        ("uncapped worker (4 busy, nice 0, any core)", Some(false)),
        ("capped worker (4 busy, nice 19, one core)", Some(true)),
    ] {
        let mut kids = load.map(|capped| busy(4, capped)).unwrap_or_default();
        std::thread::sleep(Duration::from_millis(300));
        let [i, t, b] = measure();
        for k in &mut kids {
            let _ = k.kill();
            let _ = k.wait();
        }
        lines.push(format!(
            "{name}: ingress p50 {:.3} p99 {:.3} max {:.2} ms | timer late p50 {:.3} p99 {:.3} max {:.2} ms | broadcast p50 {:.3} p99 {:.3} max {:.2} ms",
            i.0, i.1, i.2, t.0, t.1, t.2, b.0, b.1, b.2
        ));
    }
    for l in &lines {
        println!("LOAD_BENCH {l}");
    }
}
