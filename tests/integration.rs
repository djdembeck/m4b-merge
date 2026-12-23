use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use tempfile::TempDir;

/// Path to the m4b-merge binary
fn bin_path() -> PathBuf {
    let mut path = PathBuf::from(env!("CARGO_BIN_EXE_m4b-merge"));
    // Fallback for when CARGO_BIN_EXE is not set
    if !path.exists() {
        path = PathBuf::from("target/debug/m4b-merge");
    }
    path
}

/// Check if FFmpeg is available
fn ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Generate a test MP3 file using FFmpeg
fn generate_test_mp3(path: &Path, duration_secs: u32) {
    let status = Command::new("ffmpeg")
        .args(&[
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=1000:duration={}", duration_secs),
            "-acodec",
            "libmp3lame",
            "-b:a",
            "128k",
            "-ar",
            "44100",
            "-ac",
            "2",
            "-y",
        ])
        .arg(path)
        .status()
        .expect("Failed to run FFmpeg");

    assert!(status.success(), "FFmpeg failed to generate test MP3");
}

/// Generate a test M4A file using FFmpeg
fn generate_test_m4a(path: &Path, duration_secs: u32) {
    let status = Command::new("ffmpeg")
        .args(&[
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=1000:duration={}", duration_secs),
            "-acodec",
            "aac",
            "-b:a",
            "128k",
            "-ar",
            "44100",
            "-ac",
            "2",
            "-y",
        ])
        .arg(path)
        .status()
        .expect("Failed to run FFmpeg");

    assert!(status.success(), "FFmpeg failed to generate test M4A");
}

/// Read chapter titles from an M4B file using ffprobe
fn read_output_chapters(path: &Path) -> Vec<String> {
    let output = Command::new("ffprobe")
        .args(["-v", "quiet", "-print_format", "json", "-show_chapters"])
        .arg(path)
        .output()
        .expect("Failed to run ffprobe");

    assert!(output.status.success(), "ffprobe failed on {}", path.display());

    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("ffprobe output should be JSON");

    json.get("chapters")
        .and_then(|c| c.as_array())
        .map(|chapters| {
            chapters
                .iter()
                .map(|chapter| {
                    chapter
                        .get("tags")
                        .and_then(|t| t.get("title"))
                        .and_then(|t| t.as_str())
                        .unwrap_or_default()
                        .to_string()
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Read an output M4B's duration and chapter start times using ffprobe.
fn read_output_timeline(path: &Path) -> (f64, Vec<f64>) {
    let output = Command::new("ffprobe")
        .args(["-v", "quiet", "-print_format", "json", "-show_format", "-show_chapters"])
        .arg(path)
        .output()
        .expect("Failed to run ffprobe");

    assert!(output.status.success(), "ffprobe failed on {}", path.display());

    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("ffprobe output should be JSON");

    let duration = json
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| d.as_str())
        .and_then(|d| d.parse::<f64>().ok())
        .unwrap_or_default();

    let chapter_starts = json
        .get("chapters")
        .and_then(|c| c.as_array())
        .map(|chapters| {
            chapters
                .iter()
                .filter_map(|chapter| {
                    chapter
                        .get("start_time")
                        .and_then(|s| s.as_str())
                        .and_then(|s| s.parse::<f64>().ok())
                })
                .collect()
        })
        .unwrap_or_default();

    (duration, chapter_starts)
}

#[test]
fn test_cli_help() {
    let output = Command::new(bin_path()).arg("--help").output().expect("Failed to run m4b-merge");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("m4b-merge"));
    assert!(stdout.contains("--inputs"));
    assert!(stdout.contains("--output"));
}

#[test]
fn test_cli_version() {
    let output =
        Command::new(bin_path()).arg("--version").output().expect("Failed to run m4b-merge");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), format!("m4b-merge {}", m4b_merge::VERSION));
}

#[test]
fn test_check_ffmpeg() {
    let output =
        Command::new(bin_path()).arg("--check-ffmpeg").output().expect("Failed to run m4b-merge");

    if ffmpeg_available() {
        assert!(output.status.success(), "FFmpeg check should succeed when FFmpeg is available");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("FFmpeg found"));
    } else {
        assert!(!output.status.success(), "FFmpeg check should fail when FFmpeg is not available");
    }
}

#[test]
fn test_cli_no_inputs() {
    let output = Command::new(bin_path()).output().expect("Failed to run m4b-merge");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("No input") || stderr.contains("required"));
}

#[test]
fn test_machine_setup_failures_emit_parseable_json() {
    // `--machine` promises a parseable, path-free JSON document on every
    // failure path, including the setup guards that exit before any group
    // runs: no inputs, `--machine` without `--job`, an unloadable job
    // file, a `--job` flag conflict, and `--job-preview` with `--machine`.
    // Each must exit nonzero with JSON on stdout and no groups.
    let temp_dir = TempDir::new().unwrap();
    let dummy = temp_dir.path().join("dummy.mp3");
    std::fs::write(&dummy, b"not real audio").unwrap();
    let dummy_str = dummy.to_str().unwrap();
    // A loadable job for the guards that fire after `Job::load` (the
    // `--job` flag-conflict guard runs before it; the `--job-preview`
    // guard runs after).
    let job_path = temp_dir.path().join("job.json");
    std::fs::write(
        &job_path,
        format!(
            r#"{{ "schema_version": 2, "inputs": ["{dummy_str}"],
                  "input_supplied": {{ "title": "The Test Book" }},
                  "output_root": {:?} }}"#,
            temp_dir.path().join("output")
        ),
    )
    .unwrap();
    let job_str = job_path.to_str().unwrap();

    let cases = [
        (vec!["--machine"], "no input files"),
        (vec!["--machine", "-i", dummy_str], "--machine requires --job"),
        (vec!["--machine", "--job", "missing-job.json"], "failed to load job file"),
        (
            vec!["--machine", "--job", job_str, "-i", dummy_str],
            "--job is mutually exclusive with -i/--inputs",
        ),
        (
            vec!["--machine", "--job-preview", "--job", job_str],
            "--job-preview and --machine are mutually exclusive",
        ),
    ];
    for (args, expected) in cases {
        let output =
            Command::new(bin_path()).args(&args).output().expect("Failed to run m4b-merge");
        assert!(!output.status.success(), "setup failure must exit nonzero: {args:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(!stdout.is_empty(), "machine stdout must be non-empty for {args:?}");
        let doc: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!("machine stdout must parse as JSON for {args:?}: {e}\n{stdout}")
        });
        assert_eq!(doc["status"], "failed", "setup failure status: {doc}");
        assert!(
            doc["groups"].as_array().is_some_and(|groups| groups.is_empty()),
            "no group results on a setup failure: {doc}"
        );
        let error = doc["error"]
            .as_str()
            .unwrap_or_else(|| panic!("top-level error must be a string for {args:?}: {doc}"));
        assert!(error.contains(expected), "expected {expected:?} in machine error: {error}");
    }
}

#[test]
fn test_single_mp3_merge() {
    if !ffmpeg_available() {
        return;
    }

    let temp_dir = TempDir::new().unwrap();
    let input_dir = temp_dir.path().join("input");
    let output_dir = temp_dir.path().join("output");
    let completed_dir = temp_dir.path().join("completed");

    std::fs::create_dir(&input_dir).unwrap();
    std::fs::create_dir(&output_dir).unwrap();
    std::fs::create_dir(&completed_dir).unwrap();

    // Generate test MP3
    let input_file = input_dir.join("chapter1.mp3");
    generate_test_mp3(&input_file, 5);

    // Run m4b-merge
    let output = Command::new(bin_path())
        .args(&[
            "-i",
            input_file.to_str().unwrap(),
            "-o",
            output_dir.to_str().unwrap(),
            "--completed-directory",
            completed_dir.to_str().unwrap(),
        ])
        .output()
        .expect("Failed to run m4b-merge");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if !output.status.success() {
        eprintln!("stdout: {}", stdout);
        eprintln!("stderr: {}", stderr);
    }

    assert!(output.status.success(), "m4b-merge should succeed");

    // Check output file was created
    let output_files: Vec<_> = std::fs::read_dir(&output_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().map(|e| e == "m4b").unwrap_or(false))
        .collect();

    assert!(!output_files.is_empty(), "Output M4B file should be created");
}

#[test]
fn test_single_m4b_merge() {
    if !ffmpeg_available() {
        return;
    }

    let temp_dir = TempDir::new().unwrap();
    let input_dir = temp_dir.path().join("input");
    let output_dir = temp_dir.path().join("output");
    let completed_dir = temp_dir.path().join("completed");

    std::fs::create_dir(&input_dir).unwrap();
    std::fs::create_dir(&output_dir).unwrap();
    std::fs::create_dir(&completed_dir).unwrap();

    // Generate a test M4B file (M4B is an M4A with .m4b extension)
    let input_file = input_dir.join("chapter1.m4b");
    let status = Command::new("ffmpeg")
        .args(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=1000:duration=5",
            "-acodec",
            "aac",
            "-b:a",
            "128k",
            "-ar",
            "44100",
            "-ac",
            "2",
            "-y",
        ])
        .arg(&input_file)
        .status()
        .expect("Failed to run FFmpeg");
    assert!(status.success(), "FFmpeg should generate test M4B");

    // Run m4b-merge
    let output = Command::new(bin_path())
        .args(&[
            "-i",
            input_file.to_str().unwrap(),
            "-o",
            output_dir.to_str().unwrap(),
            "--completed-directory",
            completed_dir.to_str().unwrap(),
        ])
        .output()
        .expect("Failed to run m4b-merge");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if !output.status.success() {
        eprintln!("stdout: {}", stdout);
        eprintln!("stderr: {}", stderr);
    }

    assert!(output.status.success(), "m4b-merge should succeed");

    // Check output file was created
    let output_files: Vec<_> = std::fs::read_dir(&output_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().map(|e| e == "m4b").unwrap_or(false))
        .collect();

    assert!(!output_files.is_empty(), "Output M4B file should be created");
}

#[test]
fn test_multiple_mp3_merge() {
    if !ffmpeg_available() {
        return;
    }

    let temp_dir = TempDir::new().unwrap();
    let input_dir = temp_dir.path().join("input/audiobook");
    let output_dir = temp_dir.path().join("output");
    let completed_dir = temp_dir.path().join("completed");

    std::fs::create_dir_all(&input_dir).unwrap();
    std::fs::create_dir(&output_dir).unwrap();
    std::fs::create_dir(&completed_dir).unwrap();

    // Generate multiple test MP3s
    for i in 1..=3 {
        let input_file = input_dir.join(format!("chapter{:02}.mp3", i));
        generate_test_mp3(&input_file, 3);
    }

    // Run m4b-merge on the directory
    let output = Command::new(bin_path())
        .args(&[
            "-i",
            input_dir.to_str().unwrap(),
            "-o",
            output_dir.to_str().unwrap(),
            "--completed-directory",
            completed_dir.to_str().unwrap(),
        ])
        .output()
        .expect("Failed to run m4b-merge");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if !output.status.success() {
        eprintln!("stdout: {}", stdout);
        eprintln!("stderr: {}", stderr);
    }

    assert!(output.status.success(), "m4b-merge should succeed");

    // Check output file was created
    let output_files: Vec<_> = std::fs::read_dir(&output_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().map(|e| e == "m4b").unwrap_or(false))
        .collect();

    assert!(!output_files.is_empty(), "Output M4B file should be created");

    // Chapterless inputs get one generated chapter per input track.
    let chapters = read_output_chapters(&output_files[0].path());
    assert_eq!(chapters.len(), 3, "One generated chapter per input track");
    assert_eq!(chapters[0], "Chapter 01");
    assert_eq!(chapters[1], "Chapter 02");
    assert_eq!(chapters[2], "Chapter 03");

    // The chapters.txt sidecar is exported even without provider metadata.
    let sidecar = output_files[0].path().with_extension("chapters.txt");
    assert!(sidecar.exists(), "chapters.txt should be written next to the output");
    let sidecar_content = std::fs::read_to_string(&sidecar).unwrap();
    assert!(sidecar_content.contains("## album: audiobook"), "{}", sidecar_content);
    assert!(sidecar_content.contains("## total-duration: 00:00:09.0"), "{}", sidecar_content);
    assert!(sidecar_content.contains("00:00:00.000 Chapter 01"), "{}", sidecar_content);
    assert!(sidecar_content.contains("Chapter 02"), "{}", sidecar_content);
    assert!(sidecar_content.contains("Chapter 03"), "{}", sidecar_content);
}

/// Headerless VBR MP3s only expose a bitrate estimate as container duration.
/// The merged timeline and generated chapters must follow the measured packet
/// timeline, matching the same frames remuxed with a Xing header.
#[test]
fn test_xingless_vbr_mp3_timeline_and_chapters() {
    if !ffmpeg_available() {
        return;
    }

    let temp_dir = TempDir::new().unwrap();
    let input_dir = temp_dir.path().join("input/audiobook");
    let output_dir = temp_dir.path().join("output");
    std::fs::create_dir_all(&input_dir).unwrap();
    std::fs::create_dir(&output_dir).unwrap();

    for n in 1..=3 {
        let input_file = input_dir.join(format!("part{}.mp3", n));
        let status = Command::new("ffmpeg")
            .args(&[
                "-f",
                "lavfi",
                "-i",
                &format!("anoisesrc=r=44100:d=2:seed={}", n),
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=44100:cl=mono:d=8",
                "-filter_complex",
                "[0:a][1:a]concat=n=2:v=0:a=1",
                "-c:a",
                "libmp3lame",
                "-q:a",
                "0",
                "-write_xing",
                "0",
                "-y",
            ])
            .arg(&input_file)
            .status()
            .expect("Failed to run FFmpeg");
        assert!(status.success(), "FFmpeg should generate headerless VBR MP3");
    }

    let output = Command::new(bin_path())
        .args([
            "-i",
            input_dir.to_str().unwrap(),
            "-o",
            output_dir.to_str().unwrap(),
            "--api-url",
            "http://127.0.0.1:1",
        ])
        .output()
        .expect("Failed to run m4b-merge");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "m4b-merge should succeed, stdout: {stdout} stderr: {stderr}");

    let output_file = std::fs::read_dir(&output_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().map(|e| e == "m4b").unwrap_or(false))
        .expect("Output M4B file should be created");

    let (duration, chapter_starts) = read_output_timeline(&output_file);
    assert!(
        (duration - 30.03).abs() < 0.5,
        "duration should follow decoded audio (~30s), got {}",
        duration
    );
    assert_eq!(chapter_starts.len(), 3, "one generated chapter per input track");
    for (index, start) in chapter_starts.iter().enumerate() {
        let expected = index as f64 * 10.0;
        assert!(
            (start - expected).abs() < 0.5,
            "chapter {} should start near {}s, got {}",
            index + 1,
            expected,
            start
        );
    }
}

#[test]
fn test_m4a_copy_merge() {
    if !ffmpeg_available() {
        return;
    }

    let temp_dir = TempDir::new().unwrap();
    let input_dir = temp_dir.path().join("input/audiobook");
    let output_dir = temp_dir.path().join("output");

    std::fs::create_dir_all(&input_dir).unwrap();
    std::fs::create_dir(&output_dir).unwrap();

    // Generate test M4A files (should use copy mode)
    for i in 1..=2 {
        let input_file = input_dir.join(format!("track{:02}.m4a", i));
        generate_test_m4a(&input_file, 3);
    }

    // Run m4b-merge
    let output = Command::new(bin_path())
        .args(&["-i", input_dir.to_str().unwrap(), "-o", output_dir.to_str().unwrap()])
        .output()
        .expect("Failed to run m4b-merge");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if !output.status.success() {
        eprintln!("stdout: {}", stdout);
        eprintln!("stderr: {}", stderr);
    }

    assert!(output.status.success(), "m4b-merge should succeed");

    // Check output file was created
    let output_files: Vec<_> = std::fs::read_dir(&output_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().map(|e| e == "m4b").unwrap_or(false))
        .collect();

    assert!(!output_files.is_empty(), "Output M4B file should be created");
}

#[test]
fn test_dry_run() {
    let temp_dir = TempDir::new().unwrap();
    let input_dir = temp_dir.path().join("input");
    let output_dir = temp_dir.path().join("output");

    std::fs::create_dir(&input_dir).unwrap();
    std::fs::create_dir(&output_dir).unwrap();

    // Create a dummy file (won't actually be processed in dry-run)
    let input_file = input_dir.join("test.txt");
    std::fs::write(&input_file, "dummy").unwrap();

    // Run m4b-merge in dry-run mode
    let output = Command::new(bin_path())
        .args(&["--dry-run", "-i", input_dir.to_str().unwrap(), "-o", output_dir.to_str().unwrap()])
        .output()
        .expect("Failed to run m4b-merge");

    assert!(output.status.success(), "Dry run should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Dry run"));
    assert!(stdout.contains("Inputs:"));
}
#[test]
fn test_dry_run_with_audio() {
    if !ffmpeg_available() {
        return;
    }
    let temp_dir = TempDir::new().unwrap();
    let input_dir = temp_dir.path().join("input");
    let output_dir = temp_dir.path().join("output");

    std::fs::create_dir(&input_dir).unwrap();
    std::fs::create_dir(&output_dir).unwrap();

    // Generate a real MP3 file
    let mp3_path = input_dir.join("test.mp3");
    generate_test_mp3(&mp3_path, 5);

    // Run m4b-merge in dry-run mode with actual audio
    let output = Command::new(bin_path())
        .args(&["--dry-run", "-i", input_dir.to_str().unwrap(), "-o", output_dir.to_str().unwrap()])
        .output()
        .expect("Failed to run m4b-merge");

    assert!(output.status.success(), "Dry run with audio should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("DRY RUN")
            || stdout.contains("Dry run")
            || stderr.contains("DRY RUN")
            || stderr.contains("Dry run"),
        "Output should mention dry run mode"
    );

    // Verify no output M4B file was created
    let m4b_files = std::fs::read_dir(&output_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".m4b"))
        .count();
    assert_eq!(m4b_files, 0, "Dry run should not create any output files");
}

#[test]
fn test_region_rejects_invalid_value() {
    let input_dir = TempDir::new().unwrap();

    let output = Command::new(bin_path())
        .args([
            "--dry-run",
            "-i",
            input_dir.path().to_str().unwrap(),
            "--metadata-source",
            "audnexus",
            "--region",
            "xx",
        ])
        .output()
        .expect("Failed to run m4b-merge");

    assert!(!output.status.success(), "Invalid --region should be rejected by clap");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid value"), "stderr should report the invalid value");
    assert!(stderr.contains("xx"), "stderr should name the rejected value");
}

#[test]
fn test_region_accepted_with_audnexus() {
    let input_dir = TempDir::new().unwrap();
    std::fs::write(input_dir.path().join("test.txt"), "dummy").unwrap();

    let output = Command::new(bin_path())
        .args([
            "--dry-run",
            "-i",
            input_dir.path().to_str().unwrap(),
            "--metadata-source",
            "audnexus",
            "--region",
            "de",
        ])
        .output()
        .expect("Failed to run m4b-merge");

    assert!(output.status.success(), "Valid --region should be accepted end-to-end");
}

/// Single-request loopback Audnexus mock: serves `status_line` + `body` for the
/// first request and returns the request URIs it saw (as sent, path + query).
/// The connection closes after each reply.
fn audnexus_mock(status_line: &str, body: &str) -> (String, std::thread::JoinHandle<Vec<String>>) {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
    let addr = listener.local_addr().expect("listener addr");
    let status_line = status_line.to_string();
    let body = body.to_string();
    let handle = std::thread::spawn(move || {
        listener.set_nonblocking(true).expect("nonblocking listener");
        let first_request_deadline = Instant::now() + Duration::from_secs(15);
        // A handled request ends the loop once the stream is quiet for this
        // long (no retry follows for the 4xx the tests serve; any retried
        // request arrives within the client's backoff, under 1s here).
        let quiescent = Duration::from_millis(250);
        let mut uris = Vec::new();
        let mut last_request: Option<Instant> = None;
        'accept: loop {
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(pair) => break pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("listener accept failed: {e}"),
                }
                let now = Instant::now();
                if now >= first_request_deadline {
                    panic!("no request reached the listener");
                }
                if last_request.map(|last| now.duration_since(last) >= quiescent) == Some(true) {
                    break 'accept;
                }
            };
            last_request = Some(Instant::now());
            let mut buf = [0u8; 512];
            let mut request_bytes: Vec<u8> = Vec::new();
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        request_bytes.extend_from_slice(&buf[..n]);
                        if request_bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("read request: {e}"),
                }
            }
            let requested_line = BufReader::new(&request_bytes[..])
                .lines()
                .next()
                .and_then(|l| l.ok())
                .unwrap_or_default();
            let uri = requested_line.split_whitespace().nth(1).unwrap_or_default().to_string();
            uris.push(uri);
            let _ = stream.write_all(
                format!(
                    "{status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
            let _ = stream.shutdown(std::net::Shutdown::Write);
        }
        uris
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn test_region_option_reaches_audnexus_request() {
    if !ffmpeg_available() {
        return;
    }
    let temp_dir = TempDir::new().unwrap();
    let input_dir = temp_dir.path().join("input");
    let output_dir = temp_dir.path().join("output");
    std::fs::create_dir_all(&input_dir).unwrap();
    std::fs::create_dir_all(&output_dir).unwrap();
    let input_file = input_dir.join("chapter1.mp3");
    generate_test_mp3(&input_file, 2);

    // The mock 404s the lookup with the audnexus wrong-region body; a 404 is
    // a localized metadata failure (no retry), so the run proceeds without
    // metadata and we can inspect the region-tagged request it made.
    let (base, server) =
        audnexus_mock("HTTP/1.1 404 Not Found", "{\"error\":\"REGION_UNAVAILABLE\"}");

    let output = Command::new(bin_path())
        .args([
            "-i",
            input_file.to_str().unwrap(),
            "-o",
            output_dir.to_str().unwrap(),
            "-a",
            "B08XYZ1234",
            "--metadata-source",
            "audnexus",
            "--api-url",
            &base,
            "--region",
            "de",
        ])
        .output()
        .expect("Failed to run m4b-merge");

    let uris = server.join().expect("mock server join");
    assert!(!uris.is_empty(), "no request reached the audnexus mock");
    assert!(
        uris[0].contains("/books/B08XYZ1234?region=de"),
        "the CLI's --region must ride the audnexus request URL, got: {uris:?}"
    );
    // Tracing (the WARN for the region-unavailable lookup) writes to stdout.
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("'de'") && stdout.contains("B08XYZ1234"),
        "the CLI error should name region de and the metadata id, stdout: {stdout}"
    );
}

#[test]
fn test_descriptive_marker_does_not_mask_real_metadata_id() {
    if !ffmpeg_available() {
        return;
    }
    // "Unabridged" is 10 alphanumeric characters, so it is ASIN-shaped. A
    // group named `Book [Unabridged] [B08XYZ1234]` must fall through to the
    // real ASIN instead of looking up the marker and merging without metadata.
    let temp_dir = TempDir::new().unwrap();
    let group_dir = temp_dir.path().join("Book [Unabridged] [B08XYZ1234]");
    std::fs::create_dir_all(&group_dir).unwrap();
    generate_test_mp3(&group_dir.join("chapter1.mp3"), 2);

    // Both candidates 404 (a localized metadata failure, no retry), so the
    // recorded URIs prove the lookup order and the merge still completes.
    let (base, server) = audnexus_mock("HTTP/1.1 404 Not Found", "not found");

    let output = Command::new(bin_path())
        .args([
            "-i",
            group_dir.to_str().unwrap(),
            "-o",
            temp_dir.path().to_str().unwrap(),
            "--metadata-source",
            "audnexus",
            "--api-url",
            &base,
        ])
        .output()
        .expect("Failed to run m4b-merge");

    let uris = server.join().expect("mock server join");
    assert_eq!(
        uris,
        vec!["/books/Unabridged?region=us".to_string(), "/books/B08XYZ1234?region=us".to_string()],
        "the descriptive marker must not mask the real ASIN"
    );
    assert!(
        output.status.success(),
        "a localized metadata failure must not fail the merge, stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn test_non_us_region_warns_for_audiobookdb() {
    if !ffmpeg_available() {
        return;
    }
    // The id lives in the group directory name, so discovery extracts it and
    // the lookup actually reaches the mock (a 404 → IdNotFound → localized
    // metadata failure, no retry). The request list is asserted so the test
    // cannot pass while the mock receives nothing.
    let run = |region: &str| {
        let (base, server) = audnexus_mock("HTTP/1.1 404 Not Found", "not found");
        let dir = TempDir::new().unwrap();
        let group_dir = dir.path().join("book [B08XYZ1234]");
        std::fs::create_dir_all(&group_dir).unwrap();
        generate_test_mp3(&group_dir.join("chapter1.mp3"), 2);
        let output = Command::new(bin_path())
            .args([
                "-i",
                group_dir.to_str().unwrap(),
                "-o",
                dir.path().to_str().unwrap(),
                "--api-url",
                &base,
                "--region",
                region,
            ])
            .output()
            .expect("Failed to run m4b-merge");
        let uris = server.join().expect("mock server join");
        assert!(!uris.is_empty(), "no request reached the audnexus mock");
        assert!(
            uris.iter().all(|uri| uri.contains("B08XYZ1234")),
            "every lookup must target the group's metadata id, got: {uris:?}"
        );
        output
    };

    // --region de with the default (AudiobookDB) source: the CLI warns that
    // the region is ignored for AudiobookDB lookups. Tracing writes to stdout.
    let de = run("de");
    let de_stdout = String::from_utf8_lossy(&de.stdout);
    assert!(
        de.status.success(),
        "a localized metadata failure must not fail the merge, stdout: {de_stdout}"
    );
    // Case-insensitive: the assertion targets the warning's content, not the
    // product-name casing.
    let de_stdout_lower = de_stdout.to_lowercase();
    assert!(
        de_stdout_lower.contains("audiobookdb") && de_stdout_lower.contains("region"),
        "the warning should name audiobookdb and region, stdout: {de_stdout}"
    );

    // --region us (the default): no such warning.
    let us = run("us");
    let us_stdout = String::from_utf8_lossy(&us.stdout);
    assert!(
        us.status.success(),
        "a localized metadata failure must not fail the merge, stdout: {us_stdout}"
    );
    assert!(
        !us_stdout.contains("region"),
        "no region warning for the default US region, stdout: {us_stdout}"
    );
}

/// End-to-end `--job` behavior: parse the job file, load its supplied (offline)
/// metadata, process a real M4B through the pipeline, and assert the written
/// output path and the embedded tags. This is the CLI surface the plan
/// requires; the processor-level tests construct the `Processor` directly and
/// never exercise argument parsing or the job-loading path.
#[test]
fn test_job_supplied_metadata_cli_end_to_end() {
    if !ffmpeg_available() {
        return;
    }

    let temp_dir = TempDir::new().unwrap();
    let input_file = temp_dir.path().join("chapter1.m4b");
    let status = Command::new("ffmpeg")
        .args(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=1000:duration=5",
            "-acodec",
            "aac",
            "-b:a",
            "128k",
            "-ar",
            "44100",
            "-ac",
            "2",
            "-y",
        ])
        .arg(&input_file)
        .status()
        .expect("Failed to run FFmpeg");
    assert!(status.success(), "FFmpeg should generate test M4B");

    let output_dir = temp_dir.path().join("output");
    std::fs::create_dir(&output_dir).unwrap();

    // Supplied mode is authoritative and offline: no provider fetch, no
    // rematching. Title + author drive the default `{author}/{title}` path.
    // The title/author write policies are set to `write` explicitly: the
    // policy defaults are `preserve`, which would leave the freshly-merged
    // file (which carries no metadata) untouched and the tag assertions
    // would fail. The other fields default to `preserve`, a no-op here.
    let job_path = temp_dir.path().join("job.json");
    let job_json = format!(
        r#"{{ "schema_version": 2,
             "inputs": [{:?}],
             "input_supplied": {{ "title": "The Test Book",
                                  "authors": ["Jane Author"] }},
             "output_root": {:?},
             "title": "write", "authors": "write" }}"#,
        input_file, output_dir
    );
    std::fs::write(&job_path, job_json).unwrap();

    let output = Command::new(bin_path())
        .args(["--job", job_path.to_str().unwrap()])
        .output()
        .expect("Failed to run m4b-merge");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "m4b-merge --job should succeed, stdout: {stdout} stderr: {stderr}"
    );

    // The output path is derived from the supplied metadata via the default
    // `{author}/{title}` template, proving the job's metadata base drove naming.
    let expected = output_dir.join("Jane Author").join("The Test Book.m4b");
    assert!(expected.exists(), "expected output {} to exist; stdout: {stdout}", expected.display());

    // The supplied metadata must be embedded into the output M4B.
    let tag = mp4ameta::Tag::read_from_path(&expected).expect("read output tags");
    // The tagger writes title and album as separate atoms; assert both so a
    // missing `©nam` cannot pass unnoticed (a subtitle-less book carries the
    // base title in both).
    assert_eq!(tag.title(), Some("The Test Book"));
    assert_eq!(tag.album(), Some("The Test Book"));
    assert_eq!(tag.artist(), Some("Jane Author"));
}
