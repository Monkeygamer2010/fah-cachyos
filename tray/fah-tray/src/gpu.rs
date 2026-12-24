//! Which programs are using the NVIDIA GPU, and how busy each keeps it.
//!
//! The NVML calls (NVIDIA's library) run in a short-lived helper process,
//! not in the tray: the tray starts its own program again with the hidden
//! argument `--read-gpu` (HELPER_ARG), which reads the GPU once, prints the
//! answer as one line of JSON and exits. Whatever NVIDIA's library leaves
//! behind (with driver 620.85.02, open "eventfd"s: about a thousand in a few
//! hours, until the tray could not open any file) goes away with that
//! process.
//! `gpu_processes()` is what the tray calls; `helper_main()` is the helper.
//! Everything that decides what to do with the answer is in autopause.rs and
//! works on plain lists, so it can be tested on a machine without a GPU.

use nvml_wrapper::Nvml;
use nvml_wrapper::error::NvmlError;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::CStr;
use std::fs;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::event::Event;
use crate::fans::commands::{Commands, RealCommands};

/// How often the GPU is checked.
pub const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// The hidden argument that makes `fah-tray` the GPU reading helper.
pub const HELPER_ARG: &str = "--read-gpu";

/// What the helper is called in `ps`, a system monitor and messages. Not
/// "fah-tray": `pkill -x fah-tray` must find only the tray. (Linux keeps at
/// most 15 characters.)
pub const HELPER_NAME: &CStr = c"fah-tray-gpu";

/// A reading that takes longer than this is stopped and counts as failed
/// (it normally takes a fraction of a second).
pub const HELPER_LIMIT: Duration = Duration::from_secs(10);

/// One process using the GPU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuProcess {
    /// Short process name from /proc/<pid>/comm, e.g. "steam" or "FahCore_22".
    pub name: String,
    /// How busy it kept the GPU's cores recently, 0 to 100.
    pub percent: u32,
}

/// Where Linux lists PCI devices, GPUs included.
const PCI_DEVICES: &str = "/sys/bus/pci/devices";

/// Runs forever on its own thread. Reads the GPU with `read` (normally
/// `gpu_processes`; tests pass a fake) every POLL_INTERVAL while the main
/// loop wants readings, and sends each result back to it. The main loop
/// switches readings on and off by sending `true` or `false` down `control`
/// (see `should_read_gpu` in autopause.rs). Stops when the main loop is
/// gone.
pub fn monitor(
    events: Sender<Event>,
    control: Receiver<bool>,
    read: fn() -> Result<Vec<GpuProcess>, String>,
) {
    let mut reading = false;
    loop {
        // Wait for the next reading, or for the main loop to change its mind.
        match control.recv_timeout(POLL_INTERVAL) {
            Ok(wanted) => reading = wanted, // switched on: read right away
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if !reading {
            continue;
        }
        // A bug here can "panic" (crash this thread). catch_unwind turns
        // that into an error, so this thread keeps running and auto-pause
        // keeps working; otherwise readings would stop for good, and a pause
        // of ours would never end. (NVIDIA's library runs in the helper: a
        // crash there ends only the helper.)
        let result = std::panic::catch_unwind(read)
            .unwrap_or_else(|_| Err("reading the GPU failed unexpectedly".to_string()));
        if events.send(Event::Gpu(result)).is_err() {
            return;
        }
    }
}

/// True if the computer has an NVIDIA GPU, from /sys only (this does not
/// wake the GPU). Without one, auto-pause is switched off at start-up.
pub fn nvidia_gpu_present() -> bool {
    !nvidia_gpu_dirs(Path::new(PCI_DEVICES)).is_empty()
}

/// The program that reads the GPU, and how long it may take.
pub struct Helper {
    pub program: String,
    pub args: Vec<String>,
    pub limit: Duration,
}

impl Helper {
    /// This very program, started again as the helper. /proc/self/exe is
    /// the program file this process was started from, even after a
    /// package update replaced it on disk.
    pub fn this_program() -> Helper {
        Helper {
            program: "/proc/self/exe".to_string(),
            args: vec![HELPER_ARG.to_string()],
            limit: HELPER_LIMIT,
        }
    }
}

/// Lists every process using an NVIDIA GPU with its busy percentage (the
/// tray's side: the helper does the reading).
///
/// On a laptop the NVIDIA GPU powers off when nothing uses it, and asking
/// NVML about it would wake it up again and drain the battery. So we first
/// look in /sys, which does not wake it, and return an empty list while it
/// sleeps: nothing can be using a sleeping GPU, and no helper is started.
pub fn gpu_processes() -> Result<Vec<GpuProcess>, String> {
    read_with(Path::new(PCI_DEVICES), &Helper::this_program())
}

/// `gpu_processes` with the /sys folder and the helper given, for tests.
/// A helper that fails, crashes or takes too long is a failed reading.
pub(crate) fn read_with(devices_dir: &Path, helper: &Helper) -> Result<Vec<GpuProcess>, String> {
    if nvidia_gpus_asleep(devices_dir)? {
        return Ok(Vec::new());
    }
    // The command runner (fans/commands.rs): a process group of its own,
    // stopped after the time limit.
    let runner = RealCommands {
        limit: helper.limit,
        shown_as: HELPER_NAME.to_str().ok(),
    };
    let output = runner
        .run(&helper.program, &helper.args, None)
        .map_err(|problem| format!("reading the GPU failed: {problem}"))?;
    // The answer is one whole line, printed when all the reading is done. So
    // it counts even if the helper then ends badly: that says nothing about
    // the reading.
    let mut lines = output.stdout.lines();
    match lines.find_map(|line| serde_json::from_str(line).ok()) {
        Some(answer) => answer,
        None if output.success => {
            Err("reading the GPU failed: the helper gave no answer".to_string())
        }
        None => Err(format!(
            "reading the GPU failed: the helper crashed ({})",
            output.problem()
        )),
    }
}

/// `fah-tray --read-gpu`: reads the GPU once and prints the answer as one
/// line of JSON: `{"Ok":[{"name":"steam","percent":12}]}`, or
/// `{"Err":"the NVIDIA driver is not loaded"}`. The tests name another
/// folder to look for the GPU in (`fah-tray --read-gpu <folder>`), so that
/// they never read yours.
pub fn helper_main(devices_dir: Option<String>) {
    let answer = read_here(Path::new(devices_dir.as_deref().unwrap_or(PCI_DEVICES)));
    println!("{}", serde_json::json!(answer));
}

/// The reading itself, with NVML, in the helper. The GPU is checked in
/// /sys again first: it may have gone to sleep since the tray looked.
fn read_here(devices_dir: &Path) -> Result<Vec<GpuProcess>, String> {
    if nvidia_gpus_asleep(devices_dir)? {
        return Ok(Vec::new());
    }

    // Never shut down: this process ends right after the answer, and the
    // kernel takes everything back. The library's own clean-up could only
    // still go wrong, before the answer is out.
    let nvml = ManuallyDrop::new(Nvml::init().map_err(nvml_problem)?);
    let device_count = nvml.device_count().map_err(|e| e.to_string())?;

    // Ask only for samples from the last few seconds.
    let window_start = microseconds_since_epoch().saturating_sub(3_000_000);

    let mut result = Vec::new();
    for index in 0..device_count {
        let device = nvml.device_by_index(index).map_err(|e| e.to_string())?;

        // pid -> highest busy percentage in the window.
        let mut busy: HashMap<u32, u32> = HashMap::new();
        match device.process_utilization_stats(window_start) {
            Ok(samples) => {
                for sample in samples {
                    let entry = busy.entry(sample.pid).or_insert(0);
                    *entry = (*entry).max(sample.sm_util);
                }
            }
            // NVML says "not found" when there are no samples in the window.
            Err(NvmlError::NotFound) => {}
            Err(error) => return Err(format!("cannot read GPU use per process: {error}")),
        }

        // Every process with the GPU open, even if it is idle right now.
        let mut pids: Vec<u32> = busy.keys().copied().collect();
        for process in device.running_graphics_processes().unwrap_or_default() {
            pids.push(process.pid);
        }
        for process in device.running_compute_processes().unwrap_or_default() {
            pids.push(process.pid);
        }
        pids.sort();
        pids.dedup();

        for pid in pids {
            result.push(GpuProcess {
                name: process_name(pid),
                percent: busy.get(&pid).copied().unwrap_or(0),
            });
        }
    }
    Ok(result)
}

/// Returns true if all NVIDIA GPUs under `devices_dir` (normally
/// /sys/bus/pci/devices) are powered down ("suspended"), false if any is
/// awake, and an error if there is no NVIDIA GPU at all. Takes the directory
/// as an argument so the tests can use a fake one.
fn nvidia_gpus_asleep(devices_dir: &Path) -> Result<bool, String> {
    let gpus = nvidia_gpu_dirs(devices_dir);
    if gpus.is_empty() {
        return Err("no NVIDIA GPU found".to_string());
    }
    let all_asleep = gpus
        .iter()
        .all(|dir| read_trimmed(&dir.join("power/runtime_status")) == "suspended");
    Ok(all_asleep)
}

/// The /sys directories of all NVIDIA display controllers under
/// `devices_dir`: PCI vendor 0x10de, class 0x03xxxx ("display controller",
/// which leaves out the GPU's audio device).
fn nvidia_gpu_dirs(devices_dir: &Path) -> Vec<PathBuf> {
    let mut gpus = Vec::new();
    let Ok(entries) = fs::read_dir(devices_dir) else {
        return gpus;
    };
    // `flatten()` skips entries that could not be read.
    for entry in entries.flatten() {
        let dir = entry.path();
        let is_nvidia = read_trimmed(&dir.join("vendor")) == "0x10de";
        let is_display = read_trimmed(&dir.join("class")).starts_with("0x03");
        if is_nvidia && is_display {
            gpus.push(dir);
        }
    }
    gpus
}

/// Turns NVML's start-up errors into a short explanation for the tooltip.
fn nvml_problem(error: NvmlError) -> String {
    match error {
        // libnvidia-ml.so.1 is not there: nvidia-utils is not installed
        // (for example with the open-source nouveau driver).
        NvmlError::LibloadingError(_) | NvmlError::LibraryNotFound => {
            "NVIDIA's NVML library is missing (install nvidia-utils)".to_string()
        }
        NvmlError::DriverNotLoaded => "the NVIDIA driver is not loaded".to_string(),
        other => format!("cannot use NVIDIA's NVML library: {other}"),
    }
}

/// The process name the kernel shows for `pid` (at most 15 characters),
/// or "pid 1234" if the process is gone or hidden.
fn process_name(pid: u32) -> String {
    let name = read_trimmed(Path::new(&format!("/proc/{pid}/comm")));
    if name.is_empty() {
        format!("pid {pid}")
    } else {
        name
    }
}

/// A small file's contents without the trailing newline; "" if unreadable.
fn read_trimmed(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|text| text.trim().to_string())
        .unwrap_or_default()
}

/// The current time in microseconds, the unit NVML uses for timestamps.
fn microseconds_since_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::mpsc;

    /// Builds a fake /sys/bus/pci/devices with the given devices:
    /// (vendor, class, runtime_status).
    pub fn fake_sysfs(test_name: &str, devices: &[(&str, &str, &str)]) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("fah-tray-{}-{test_name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (i, (vendor, class, status)) in devices.iter().enumerate() {
            let dir = root.join(format!("0000:0{i}:00.0"));
            fs::create_dir_all(dir.join("power")).unwrap();
            fs::write(dir.join("vendor"), format!("{vendor}\n")).unwrap();
            fs::write(dir.join("class"), format!("{class}\n")).unwrap();
            fs::write(dir.join("power/runtime_status"), format!("{status}\n")).unwrap();
        }
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn hybrid_laptop_with_sleeping_nvidia_gpu() {
        // Intel iGPU awake, NVIDIA GPU and its audio function asleep.
        let sysfs = fake_sysfs(
            "asleep",
            &[
                ("0x8086", "0x030000", "active"),
                ("0x10de", "0x030000", "suspended"),
                ("0x10de", "0x040300", "suspended"),
            ],
        );
        assert_eq!(nvidia_gpus_asleep(&sysfs), Ok(true));
    }

    #[test]
    fn awake_nvidia_gpu() {
        let sysfs = fake_sysfs(
            "awake",
            &[
                ("0x8086", "0x030000", "active"),
                ("0x10de", "0x030200", "active"),
            ],
        );
        assert_eq!(nvidia_gpus_asleep(&sysfs), Ok(false));
    }

    #[test]
    fn no_nvidia_gpu() {
        let sysfs = fake_sysfs("none", &[("0x8086", "0x030000", "active")]);
        assert!(nvidia_gpus_asleep(&sysfs).is_err());
        assert!(nvidia_gpu_dirs(&sysfs).is_empty());
    }

    #[test]
    fn two_nvidia_gpus_one_awake() {
        let sysfs = fake_sysfs(
            "two",
            &[
                ("0x10de", "0x030000", "suspended"),
                ("0x10de", "0x030200", "active"),
            ],
        );
        assert_eq!(nvidia_gpu_dirs(&sysfs).len(), 2);
        assert_eq!(nvidia_gpus_asleep(&sysfs), Ok(false));
    }

    /// A GPU reader for tests: one program using 50%. Tests never read the
    /// real GPU (that could wake a sleeping laptop GPU, and its answer
    /// depends on the machine).
    fn one_program() -> Result<Vec<GpuProcess>, String> {
        Ok(vec![GpuProcess {
            name: "game".to_string(),
            percent: 50,
        }])
    }

    #[test]
    fn the_monitor_reads_only_when_asked() {
        let (events, readings) = mpsc::channel();
        let (control, control_receiver) = mpsc::channel();
        std::thread::spawn(move || monitor(events, control_receiver, one_program));

        // Off at first: nothing for longer than one poll interval.
        let quiet = POLL_INTERVAL + Duration::from_millis(500);
        assert!(readings.recv_timeout(quiet).is_err());

        // On: a reading comes at once.
        control.send(true).unwrap();
        let first = readings.recv_timeout(Duration::from_secs(1));
        assert!(
            matches!(&first, Ok(Event::Gpu(Ok(list))) if list[0].name == "game"),
            "{first:?}"
        );

        // Off again: quiet again.
        control.send(false).unwrap();
        while readings.try_recv().is_ok() {} // a reading that was on its way
        assert!(readings.recv_timeout(quiet).is_err());
    }

    /// Panics the first time it is called, then finds nothing.
    fn crashes_once() -> Result<Vec<GpuProcess>, String> {
        static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            panic!("a bug in the GPU library (this panic is part of a test)");
        }
        Ok(Vec::new())
    }

    #[test]
    fn the_monitor_survives_a_crash_while_reading() {
        let (events, readings) = mpsc::channel();
        let (control, control_receiver) = mpsc::channel();
        std::thread::spawn(move || monitor(events, control_receiver, crashes_once));
        control.send(true).unwrap();
        let wait = POLL_INTERVAL + Duration::from_secs(1);
        let first = readings.recv_timeout(wait);
        assert!(matches!(first, Ok(Event::Gpu(Err(_)))), "{first:?}");
        let second = readings.recv_timeout(wait);
        assert!(matches!(second, Ok(Event::Gpu(Ok(_)))), "{second:?}");
    }

    #[test]
    fn names_of_missing_processes() {
        // The test program is called fah_tray-<hash>; the kernel cuts names
        // to 15 characters.
        let own_name = process_name(std::process::id());
        assert!(
            own_name.starts_with("fah_tray-") && own_name.len() <= 15,
            "{own_name}"
        );
        assert_eq!(process_name(u32::MAX), format!("pid {}", u32::MAX));
    }

    /// A stand-in helper: a shell script in place of `fah-tray --read-gpu`.
    fn shell(script: &str, limit: Duration) -> Helper {
        Helper {
            program: "sh".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            limit,
        }
    }

    #[test]
    fn a_sleeping_gpu_starts_no_helper() {
        let sysfs = fake_sysfs("helper-asleep", &[("0x10de", "0x030000", "suspended")]);
        let missing = Helper {
            program: "/nonexistent/fah-tray".to_string(),
            args: Vec::new(),
            limit: HELPER_LIMIT,
        };
        assert_eq!(read_with(&sysfs, &missing), Ok(Vec::new()));
    }

    #[test]
    fn the_reading_comes_from_the_helper_process() {
        let sysfs = fake_sysfs("helper-awake", &[("0x10de", "0x030000", "active")]);
        // The helper names its own process ID: the reading was not made in
        // the tray's process.
        let helper = shell(
            r#"echo "some other line"; echo "{\"Ok\":[{\"name\":\"pid $$\",\"percent\":34}]}""#,
            HELPER_LIMIT,
        );
        let list = read_with(&sysfs, &helper).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].percent, 34);
        assert_ne!(list[0].name, format!("pid {}", std::process::id()));
        // NVML's own problems come back as the reading's problem.
        let helper = shell(
            r#"echo '{"Err":"the NVIDIA driver is not loaded"}'"#,
            HELPER_LIMIT,
        );
        assert_eq!(
            read_with(&sysfs, &helper),
            Err("the NVIDIA driver is not loaded".to_string())
        );
    }

    #[test]
    fn a_helper_that_fails_crashes_or_hangs_is_a_failed_reading() {
        let sysfs = fake_sysfs("helper-fails", &[("0x10de", "0x030000", "active")]);
        let crashed = read_with(
            &sysfs,
            &shell("echo 'Segmentation fault' >&2; exit 139", HELPER_LIMIT),
        )
        .unwrap_err();
        assert_eq!(
            crashed,
            "reading the GPU failed: the helper crashed (Segmentation fault)"
        );
        let silent = read_with(&sysfs, &shell("true", HELPER_LIMIT)).unwrap_err();
        assert!(silent.contains("gave no answer"), "{silent}");
        let started = std::time::Instant::now();
        let slow = read_with(&sysfs, &shell("sleep 30", Duration::from_secs(1))).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "stopped in time"
        );
        assert_eq!(
            slow,
            "reading the GPU failed: fah-tray-gpu did not finish within 1 seconds"
        );
        // An answer that was given in full counts, however the helper ends.
        let late = shell(r#"echo '{"Ok":[]}'; exit 139"#, HELPER_LIMIT);
        assert_eq!(read_with(&sysfs, &late), Ok(Vec::new()));
        let missing = Helper {
            program: "/nonexistent/fah-tray".to_string(),
            args: Vec::new(),
            limit: HELPER_LIMIT,
        };
        let missing = read_with(&sysfs, &missing).unwrap_err();
        assert_eq!(
            missing,
            "reading the GPU failed: fah-tray-gpu is not installed"
        );
    }

    #[test]
    fn the_helper_is_this_program_under_a_name_of_its_own() {
        // /proc/self/exe is the test program here. It does not know the
        // argument and says so: this program was started, with it.
        let sysfs = fake_sysfs("helper-self", &[("0x10de", "0x030000", "active")]);
        let answer = read_with(&sysfs, &Helper::this_program()).unwrap_err();
        assert!(
            answer.contains("Unrecognized option: 'read-gpu'"),
            "{answer}"
        );
        // Its command line in `ps` starts with its name.
        let helper = shell(
            r#"echo "{\"Err\":\"$(head -c 12 /proc/$$/cmdline)\"}""#,
            HELPER_LIMIT,
        );
        assert_eq!(read_with(&sysfs, &helper), Err("fah-tray-gpu".to_string()));
    }

    /// Opens `count` eventfds and never closes them, as NVIDIA's library did
    /// with driver 620.85.02.
    pub fn leak_eventfds(count: usize) {
        for _ in 0..count {
            // SAFETY: eventfd only makes a new descriptor; it is left open
            // on purpose.
            unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
        }
    }

    /// A stand-in GPU helper that leaks: started by the open-files test in
    /// app.rs as this test program with this one test, it leaks a few
    /// eventfds and answers. Does nothing harmful in a run of the ignored
    /// tests.
    #[test]
    #[ignore = "runs only as a stand-in GPU helper of the open-files test (app.rs)"]
    fn leaky_helper() {
        leak_eventfds(5);
        // On a line of its own: the test program wrote "test … " before it.
        println!();
        println!(r#"{{"Ok":[{{"name":"game","percent":50}}]}}"#);
    }
}
