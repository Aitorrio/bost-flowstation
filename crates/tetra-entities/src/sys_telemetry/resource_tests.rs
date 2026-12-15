use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

fn stat(counters: &str, cpus: &[u16]) -> Vec<u8> {
    let mut text = format!("cpu {counters}\n");
    for index in cpus {
        text.push_str(&format!("cpu{index} 0 0 0 0 0 0 0 0 0 0\n"));
    }
    text.into_bytes()
}
fn sample_cpu(event: TelemetryEvent) -> (Option<u16>, Option<f32>) {
    let TelemetryEvent::SysResourceSnapshot {
        cpu_logical_cores,
        cpu_busy_percent,
        ..
    } = event
    else {
        panic!("resource event expected");
    };
    (cpu_logical_cores, cpu_busy_percent)
}

#[test]
fn first_cpu_sample_is_unknown_then_normalized_across_online_cores() {
    let mut sampler = ResourceSampler::default();
    let one = stat("100 0 0 100 0 0 0 0 0 0", &[0, 1, 2, 3]);
    let two = stat("200 0 0 400 0 0 0 0 0 0", &[0, 1, 2, 3]);
    assert_eq!(sample_cpu(sampler.sample(1, Some(&one), None, None, None)), (Some(4), None));
    assert_eq!(sample_cpu(sampler.sample(1, Some(&two), None, None, None)), (Some(4), Some(25.0)));
}

#[test]
fn cpu_reset_zero_delta_missing_sample_and_reconnect_are_not_zero_percent() {
    let mut sampler = ResourceSampler::default();
    let one = stat("100 0 0 100 0 0 0 0", &[0]);
    let reset = stat("1 0 0 1 0 0 0 0", &[0]);
    sampler.sample(1, Some(&one), None, None, None);
    assert_eq!(sample_cpu(sampler.sample(1, Some(&one), None, None, None)).1, None);
    assert_eq!(sample_cpu(sampler.sample(1, Some(&reset), None, None, None)).1, None);
    assert_eq!(sample_cpu(sampler.sample(1, None, None, None, None)), (None, None));
    assert_eq!(sample_cpu(sampler.sample(1, Some(&one), None, None, None)).1, None);
    assert_eq!(sample_cpu(sampler.sample(2, Some(&one), None, None, None)).1, None);
}

#[test]
fn cpu_hotplug_even_with_same_core_count_resets_the_baseline() {
    let one = parse_cpu(&stat("10 0 0 10 0 0 0 0", &[0, 1])).unwrap();
    let changed = parse_cpu(&stat("20 0 0 20 0 0 0 0", &[0, 2])).unwrap();
    assert_eq!(cpu_busy(&one, &changed), None);
    let removed = parse_cpu(&stat("20 0 0 20 0 0 0 0", &[0])).unwrap();
    assert_eq!(cpu_busy(&one, &removed), None);
}

#[test]
fn guest_counters_are_not_double_counted_and_iowait_is_idle() {
    let one = parse_cpu(&stat("100 0 0 100 10 0 0 0 40 0", &[0])).unwrap();
    let two = parse_cpu(&stat("200 0 0 200 110 0 0 0 140 0", &[0])).unwrap();
    let value = cpu_busy(&one, &two).unwrap();
    assert!((value - 100.0 / 3.0).abs() < 0.001);
    let iowait_decreased = parse_cpu(&stat("200 0 0 200 9 0 0 0", &[0])).unwrap();
    assert_eq!(cpu_busy(&one, &iowait_decreased), None);
}

#[test]
fn zero_and_full_cpu_busy_are_real_values_not_unknown() {
    let one = parse_cpu(&stat("100 0 0 100 0 0 0 0", &[0, 1])).unwrap();
    let idle = parse_cpu(&stat("100 0 0 200 0 0 0 0", &[0, 1])).unwrap();
    let busy = parse_cpu(&stat("200 0 0 100 0 0 0 0", &[0, 1])).unwrap();
    assert_eq!(cpu_busy(&one, &idle), Some(0.0));
    assert_eq!(cpu_busy(&one, &busy), Some(100.0));
}

#[test]
fn malformed_cpu_data_and_duplicate_online_cpu_are_unknown() {
    for bytes in [
        b"cpu 1 2 3\ncpu0 1 2 3 4\n".as_slice(),
        b"cpu bad 1 2 3\ncpu0 1 2 3 4\n",
        b"cpu 1 2 3 4\n",
        b"cpu 1 2 3 4\ncpu0 1\ncpu0 2\n",
        b"cpu 1 2 3 4\ncpu65536 1\n",
        b"\xff",
    ] {
        assert!(parse_cpu(bytes).is_none());
    }
}

#[test]
fn memory_uses_available_not_free_and_converts_kib_to_bytes() {
    assert_eq!(
        parse_memory(b"MemTotal: 8192 kB\nMemAvailable: 6144 kB\nMemFree: 12 kB\n"),
        (Some(8192 * 1024), Some(6144 * 1024))
    );
    assert_eq!(
        parse_memory(b"MemTotal: 8192 kB\nMemAvailable: 0 kB\n"),
        (Some(8192 * 1024), Some(0))
    );
    assert_eq!(parse_memory(b"MemTotal: 8192 kB\nMemFree: 4096 kB\n"), (Some(8192 * 1024), None));
}

#[test]
fn invalid_memory_never_wraps_clamps_or_invents_capacity() {
    for bytes in [
        b"MemTotal: 0 kB\nMemAvailable: 0 kB\n".as_slice(),
        b"MemTotal: -1 kB\n",
        b"MemTotal: 18446744073709551615 kB\n",
        b"MemTotal: 10 MB\n",
        b"MemTotal: 10 kB\nMemTotal: 20 kB\n",
        b"\xff",
    ] {
        assert_eq!(parse_memory(bytes), (None, None));
    }
    assert_eq!(parse_memory(b"MemTotal: 8 kB\nMemAvailable: 9 kB\n"), (Some(8192), None));
    assert_eq!(parse_memory(b"MemTotal: 8 kB\nMemAvailable: nope kB\n"), (Some(8192), None));
}

#[test]
fn raspberry_pi_model_comes_only_from_a_bounded_valid_model_label() {
    for model in [
        "Raspberry Pi 5 Model B Rev 1.0",
        "Raspberry Pi 4 Model B Rev 1.5",
        "Raspberry Pi 3 Model B Plus Rev 1.3",
        "Raspberry Pi 2 Model B Rev 1.1",
        "Raspberry Pi Model B Rev 2",
        "Raspberry Pi Zero 2 W Rev 1.0",
    ] {
        let terminated = format!("{model}\0");
        assert_eq!(parse_board_model(terminated.as_bytes()).as_deref(), Some(model));
    }
    for invalid in [
        b"".as_slice(),
        b"Other Board Model 5",
        b"Raspberry Pi ",
        b"Raspberry Pi 5\n",
        b"Raspberry Pi\t5",
        b"Raspberry Pi 5\0Serial",
        b"Raspberry Pi 5\xff",
    ] {
        assert_eq!(parse_board_model(invalid), None);
    }
    assert_eq!(parse_board_model(&vec![b'A'; 257]), None);
    assert_eq!(parse_board_model(format!("Raspberry Pi {}", "A".repeat(120)).as_bytes()), None);
}

#[test]
fn file_reads_are_bounded_and_model_falls_back_without_reading_any_identity_file() {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "station-resource-test-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&dir).unwrap();
    let first = dir.join("first-model");
    let second = dir.join("second-model");
    std::fs::write(&first, vec![b'X'; 257]).unwrap();
    std::fs::write(&second, b"Raspberry Pi 5 Model B Rev 1.0\0").unwrap();
    assert!(read_bounded(&first, 256).is_none());
    assert_eq!(
        read_board_model(&[&first, &second]).as_deref(),
        Some("Raspberry Pi 5 Model B Rev 1.0")
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn generation_requests_coalesce_and_new_connection_resets_cpu_sample() {
    let now = Instant::now();
    assert!(should_sample(None, None, 1, now));
    assert!(!should_sample(Some(1), Some(now), 1, now + Duration::from_millis(200)));
    assert!(should_sample(Some(1), Some(now), 2, now + Duration::from_millis(200)));
    assert!(!should_sample(Some(2), Some(now), 2, now + Duration::from_millis(500)));
    assert!(should_sample(Some(2), Some(now), 2, now + Duration::from_secs(2)));
    let mut sampler = ResourceSampler::default();
    let one = stat("100 0 0 100 0 0 0 0", &[0]);
    let two = stat("200 0 0 200 0 0 0 0", &[0]);
    sampler.sample(1, Some(&one), None, None, None);
    assert_eq!(sample_cpu(sampler.sample(2, Some(&two), None, None, None)).1, None);
}

#[test]
fn installed_ram_uses_revision_memory_bits_without_rounding_linux_total() {
    let model = Some("Raspberry Pi 5 Model B Rev 1.0");
    let revision = 0x00d04170u32.to_be_bytes(); // Documented new flag +memory code5.
    assert_eq!(parse_installed_memory(&revision, model), Some(8 * 1024 * 1024 * 1024));
    for code in 0..=6 {
        let revision = ((1u32 << 23) | (code << 20)).to_be_bytes();
        assert_eq!(parse_installed_memory(&revision, model), Some((256u64 * 1024 * 1024) << code));
    }
    let mut sampler = ResourceSampler::default();
    let event = sampler.sample(
        1,
        None,
        Some(b"MemTotal: 8000000 kB\nMemAvailable: 6000000 kB\n"),
        model.map(str::to_string),
        parse_installed_memory(&revision, model),
    );
    let TelemetryEvent::SysResourceSnapshot {
        memory_total_bytes,
        memory_installed_bytes,
        ..
    } = event
    else {
        panic!("resource event expected")
    };
    assert_eq!(memory_total_bytes, Some(8_192_000_000));
    assert_eq!(memory_installed_bytes, Some(8_589_934_592));
}

#[test]
fn unknown_other_ambiguous_or_non_raspberry_revision_does_not_invent_capacity() {
    let model = Some("Raspberry Pi 5 Model B Rev 1.0");
    assert_eq!(parse_installed_memory(&0x00f04170u32.to_be_bytes(), model), None); // Other, not32GiB.
    assert_eq!(parse_installed_memory(&0x00000015u32.to_be_bytes(), model), None); // Officially ambiguous legacy.
    assert_eq!(parse_installed_memory(&[0, 1, 2], model), None);
    assert_eq!(parse_installed_memory(&[0, 1, 2, 3, 4], model), None);
    assert_eq!(parse_installed_memory(&0x00d04170u32.to_be_bytes(), None), None);
    assert_eq!(parse_installed_memory(&0x00d04170u32.to_be_bytes(), Some("Other Board")), None);
    assert_eq!(
        parse_installed_memory(&0x00000002u32.to_be_bytes(), Some("Raspberry Pi Model B Rev 1.0")),
        Some(256 * 1024 * 1024)
    );
    assert_eq!(
        parse_installed_memory(&0x0000000du32.to_be_bytes(), Some("Raspberry Pi Model B Rev 2")),
        Some(512 * 1024 * 1024)
    );
}
