use crate::{engine::Workers, selftest::Fixture};
use anyhow::{Result, ensure};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    mem::{size_of, zeroed},
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::FILETIME,
    System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX2},
        Threading::{GetCurrentProcess, GetProcessTimes},
    },
};

#[derive(Clone, Copy, Default, Serialize)]
pub struct Memory {
    pub total_working_set_mib: f64,
    pub private_working_set_mib: f64,
    pub private_commit_mib: f64,
}
pub fn memory() -> Result<Memory> {
    let mut c: PROCESS_MEMORY_COUNTERS_EX2 = unsafe { zeroed() };
    c.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
    if unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut c as *mut PROCESS_MEMORY_COUNTERS_EX2).cast(),
            c.cb,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(Memory {
        total_working_set_mib: c.WorkingSetSize as f64 / 1048576.0,
        private_working_set_mib: c.PrivateWorkingSetSize as f64 / 1048576.0,
        private_commit_mib: c.PrivateUsage as f64 / 1048576.0,
    })
}
pub fn cpu_ms() -> Result<f64> {
    let (mut creation, mut exit, mut kernel, mut user): (FILETIME, FILETIME, FILETIME, FILETIME) =
        unsafe { zeroed() };
    if unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    let ticks = |v: FILETIME| ((v.dwHighDateTime as u64) << 32) | v.dwLowDateTime as u64;
    Ok((ticks(kernel) + ticks(user)) as f64 / 10000.0)
}
#[derive(Serialize)]
struct Report {
    build: &'static str,
    files: usize,
    bytes_per_file: usize,
    workers: usize,
    rate_mib_per_second: f64,
    file_limit: u32,
    elapsed_ms: f64,
    files_per_second: f64,
    cpu_ms: f64,
    cpu_ms_per_file: f64,
    steady_cpu_ms_per_file: Option<f64>,
    active_memory: Memory,
    peak_private_working_set_mib: f64,
    mean_private_working_set_mib: f64,
    claim_transactions: u64,
    content_sha256_verified: bool,
    tray_included: bool,
    local_only: bool,
    dataset: String,
    dataset_sha256: String,
}
pub fn run(files: usize, size: usize, rate: f64, file_limit: u32, tray: bool) -> Result<()> {
    ensure!(
        (1..=65536).contains(&files) && (1..=16 * 1024 * 1024).contains(&size),
        "Benchmark size is out of bounds"
    );
    ensure!(
        (files as u64) * (size as u64) <= 1024 * 1024 * 1024,
        "Benchmark data is capped at 1 GiB"
    );
    let f = Fixture::new("benchmark", |s| {
        s.max_megabytes_per_second = rate;
        s.max_files_per_second = file_limit;
        s.copy_checkpoint_megabytes = 32;
    })?;
    f.config.settings.validate()?;
    let mut payload = vec![0u8; size];
    compatible_random(&mut payload);
    let dataset_sha256 = Sha256::digest(&payload)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect();
    for batch in (0..files).step_by(256) {
        let mut entries = Vec::with_capacity(256);
        for i in batch..(batch + 256).min(files) {
            let name = format!("d{}/f{i}", i % 32);
            f.file(&name, &payload)?;
            let mut entry = f.entry(&name, i as i64, 10);
            entry.key = format!("f{i}");
            entries.push(entry);
        }
        f.enqueue(&entries)?;
    }
    drop(payload);
    f.store
        .lock()
        .unwrap()
        .conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    let snapshot = Arc::new(std::sync::Mutex::new(f.store.lock().unwrap().status()?));
    let traffic = Arc::new(crate::rate::Traffic::default());
    let budget = Arc::new(crate::bandwidth::Budget::new(&f.config, false));
    let _tray = if tray {
        Some(crate::tray::Tray::start(
            snapshot.clone(),
            traffic.clone(),
            budget.clone(),
            None,
        )?)
    } else {
        None
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    let cpu_started = cpu_ms()?;
    let mut workers = Workers::observed(
        f.config.clone(),
        f.store.clone(),
        f.log.clone(),
        vec![f.volume.clone()],
        cancel,
        traffic.clone(),
        budget,
    )?;
    let mut steady = None;
    let mut sample_at = Instant::now();
    let mut peak = 0f64;
    let mut samples = Vec::new();
    let mut current = Memory::default();
    loop {
        workers.schedule()?;
        f.store.lock().unwrap().flush(false)?;
        if Instant::now() >= sample_at {
            current = memory()?;
            peak = peak.max(current.private_working_set_mib);
            samples.push(current.private_working_set_mib);
            if steady.is_none() && started.elapsed() >= Duration::from_secs(5) {
                steady = Some((cpu_ms()?, f.store.lock().unwrap().status()?[0].copied_files));
            }
            if tray {
                *snapshot.lock().unwrap() = f.store.lock().unwrap().status()?;
            }
            sample_at = Instant::now() + Duration::from_millis(100);
        }
        if !workers.busy() {
            f.store.lock().unwrap().flush(true)?;
            if f.store.lock().unwrap().active_count(f.volume.volume.id)? == 0 {
                break;
            }
        }
        ensure!(
            started.elapsed() < Duration::from_secs(180),
            "Benchmark timed out"
        );
        workers.wake.wait(Duration::from_millis(20));
    }
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let cpu_end = cpu_ms()?;
    current = memory().unwrap_or(current);
    let status = f.store.lock().unwrap().status()?;
    ensure!(
        status[0].copied_files == files as i64 && status[0].copied_bytes == (files * size) as i64,
        "Benchmark job/byte totals mismatch"
    );
    let live = traffic.totals();
    ensure!(
        live.files == files as u64 && live.bytes == (files * size) as u64,
        "Live tray counters differ from verified copy totals"
    );
    let claim_transactions = f.store.lock().unwrap().claim_transactions;
    let report = Report {
        build: "Rust",
        files,
        bytes_per_file: size,
        workers: 2,
        rate_mib_per_second: rate,
        file_limit,
        elapsed_ms,
        files_per_second: files as f64 * 1000.0 / elapsed_ms,
        cpu_ms: cpu_end - cpu_started,
        cpu_ms_per_file: (cpu_end - cpu_started) / files as f64,
        steady_cpu_ms_per_file: steady.and_then(|(cpu, jobs)| {
            let n = files as i64 - jobs;
            (n > 0).then_some((cpu_end - cpu) / n as f64)
        }),
        active_memory: current,
        peak_private_working_set_mib: peak,
        mean_private_working_set_mib: samples.iter().sum::<f64>() / samples.len().max(1) as f64,
        claim_transactions,
        content_sha256_verified: true,
        tray_included: tray,
        local_only: true,
        dataset: f.root.display().to_string(),
        dataset_sha256,
    };
    workers.shutdown()?;
    for i in 0..files {
        let name = format!("d{}/f{i}", i % 32);
        ensure!(
            crate::selftest::digest(&f.root.join("source").join(&name))?
                == crate::selftest::digest(&f.root.join("destination").join(&name))?,
            "Copied content mismatch: {name}"
        );
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

// .NET's seeded Random(42) compatibility generator, matching the C# comparison dataset.
fn compatible_random(bytes: &mut [u8]) {
    const BIG: i32 = i32::MAX;
    let mut seeds = [0i32; 56];
    let mut mj = 161803398 - 42;
    seeds[55] = mj;
    let mut mk = 1;
    for i in 1..55 {
        let slot = (21 * i) % 55;
        seeds[slot] = mk;
        mk = mj - mk;
        if mk < 0 {
            mk += BIG;
        }
        mj = seeds[slot];
    }
    for _ in 1..5 {
        for i in 1..56 {
            seeds[i] -= seeds[1 + (i + 30) % 55];
            if seeds[i] < 0 {
                seeds[i] += BIG;
            }
        }
    }
    let (mut a, mut b) = (0, 21);
    for byte in bytes {
        a += 1;
        if a >= 56 {
            a = 1;
        }
        b += 1;
        if b >= 56 {
            b = 1;
        }
        let mut value = seeds[a] - seeds[b];
        if value == BIG {
            value -= 1;
        }
        if value < 0 {
            value += BIG;
        }
        seeds[a] = value;
        *byte = (value % 256) as u8;
    }
}
