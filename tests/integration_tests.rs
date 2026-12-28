use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ffind_test_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self { path: dir }
    }

    fn create_file(&self, rel_path: &str, content: &[u8]) -> PathBuf {
        let path = self.path.join(rel_path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut f = File::create(&path).unwrap();
        f.write_all(content).unwrap();
        path
    }

    fn create_dir(&self, rel_path: &str) -> PathBuf {
        let path = self.path.join(rel_path);
        fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_ffind(args: &[&str], cwd: &Path) -> (String, String, bool) {
    let bin = env!("CARGO_BIN_EXE_ffind");
    let output = Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("failed to execute ffind binary");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    (stdout, stderr, output.status.success())
}

fn run_ffind_with_closed_stdout(args: &[&str], cwd: &Path) -> std::process::ExitStatus {
    use std::os::unix::io::FromRawFd;
    use std::os::unix::process::CommandExt;

    let mut fds = [0i32; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    unsafe {
        libc::close(fds[0]);
    }
    let stdout = unsafe { File::from_raw_fd(fds[1]) };

    let bin = env!("CARGO_BIN_EXE_ffind");
    let mut command = Command::new(bin);
    command
        .args(args)
        .current_dir(cwd)
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::piped());

    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            Ok(())
        });
    }

    command
        .output()
        .expect("failed to execute ffind binary")
        .status
}

#[test]
fn test_spaces_and_quotes_in_filenames() {
    let dir = TempTestDir::new("spaces_quotes");
    dir.create_file("hello world.txt", b"1");
    dir.create_file("special'\"quote.txt", b"2");

    let (stdout, _, success) = run_ffind(&["txt"], &dir.path);
    assert!(success);
    assert!(stdout.contains("hello world.txt"));
    assert!(stdout.contains("special'\"quote.txt"));
}

#[test]
fn test_exec_with_spaces_preserves_arguments() {
    let dir = TempTestDir::new("exec_spaces");
    dir.create_file("file with spaces.txt", b"content");

    let (stdout, _, success) =
        run_ffind(&["file with spaces", "-X", "echo", "--flag={}"], &dir.path);
    assert!(success);
    assert!(stdout.contains("--flag="));
    assert!(stdout.contains("file with spaces.txt"));
}

#[test]
fn test_symlink_follow_and_cycle_prevention() {
    let dir = TempTestDir::new("symlinks");
    let real_dir = dir.create_dir("real_sub");
    dir.create_file("real_sub/target.txt", b"target");

    let symlink_dir = dir.path.join("link_to_sub");
    symlink(&real_dir, &symlink_dir).unwrap();

    let cycle_link = dir.path.join("real_sub/loop_to_parent");
    symlink(&dir.path, &cycle_link).unwrap();

    let (stdout_no_follow, _, success_no_follow) = run_ffind(&["target.txt"], &dir.path);
    assert!(success_no_follow);
    let count_no_follow = stdout_no_follow.lines().count();
    assert_eq!(count_no_follow, 1);

    let (stdout_follow, _, success_follow) = run_ffind(&["-L", "target.txt"], &dir.path);
    assert!(success_follow);
    assert!(stdout_follow.contains("real_sub/target.txt"));
    assert!(stdout_follow.contains("link_to_sub/target.txt"));
}

#[test]
fn test_broken_symlink() {
    let dir = TempTestDir::new("broken_symlink");
    let broken = dir.path.join("dangling_link");
    symlink("/nonexistent/file/path/surely", &broken).unwrap();

    let (_, _, success_follow) = run_ffind(&["-L"], &dir.path);
    assert!(success_follow);
    let (stdout_regular, _, success_regular) = run_ffind(&[], &dir.path);
    assert!(success_regular);
    assert!(stdout_regular.contains("dangling_link"));

    let (stdout_json, _, success_json) =
        run_ffind(&["-L", "--json", "-x", "dangling_link"], &dir.path);
    assert!(success_json);
    let record: serde_json::Value = serde_json::from_str(stdout_json.trim()).unwrap();
    let metadata = fs::symlink_metadata(&broken).unwrap();
    assert_eq!(record["type"], "symlink");
    assert_eq!(record["size"].as_u64(), Some(metadata.size()));
    assert_eq!(record["mtime"].as_i64(), Some(metadata.mtime()));
    assert_eq!(record["mode"].as_u64(), Some(metadata.mode() as u64));
}

#[test]
fn test_nested_gitignore_rules() {
    let dir = TempTestDir::new("gitignore");
    dir.create_file(".gitignore", b"ignored_dir/\n*.tmp\n");
    dir.create_file("ignored_dir/secret.txt", b"secret");
    dir.create_file("sub/.gitignore", b"!important.tmp\n");
    dir.create_file("sub/normal.txt", b"normal");
    dir.create_file("sub/trash.tmp", b"trash");
    dir.create_file("sub/important.tmp", b"keep");

    let (stdout, _, success) = run_ffind(&[], &dir.path);
    assert!(success);
    assert!(!stdout.contains("ignored_dir"));
    assert!(!stdout.contains("secret.txt"));
    assert!(!stdout.contains("trash.tmp"));
    assert!(stdout.contains("normal.txt"));
    assert!(stdout.contains("important.tmp"));
}

#[test]
fn test_absolute_path_flag() {
    let dir = TempTestDir::new("abs_path");
    dir.create_file("target_file.rs", b"fn main() {}");

    let (stdout, _, success) = run_ffind(&["-a", "target_file.rs"], &dir.path);
    assert!(success);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with('/'));
    assert!(lines[0].ends_with("target_file.rs"));
}

#[test]
fn test_json_streaming_output() {
    let dir = TempTestDir::new("json_test");
    dir.create_file("sample.rs", b"pub struct X;");

    let (stdout, _, success) = run_ffind(&["--json", "sample.rs"], &dir.path);
    assert!(success);
    let line = stdout.lines().next().unwrap();
    let parsed: serde_json::Value = serde_json::from_str(line).unwrap();
    assert_eq!(parsed["type"], "file");
    assert!(parsed["size"].as_u64().unwrap() > 0);
    assert!(parsed["mtime"].as_i64().unwrap() > 0);
    assert!(parsed["path"].as_str().unwrap().contains("sample.rs"));
    assert!(
        parsed["uid"].is_u64(),
        "json always stats entries and must expose uid: {parsed}"
    );
}

#[test]
fn test_limit_early_stopping() {
    let dir = TempTestDir::new("limit_test");
    for i in 0..50 {
        dir.create_file(&format!("file_{:02}.txt", i), b"content");
    }

    let (stdout, _, success) = run_ffind(&["--limit", "5", "file_"], &dir.path);
    assert!(success);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 5);
}

#[test]
fn test_max_depth_boundaries() {
    let dir = TempTestDir::new("max_depth");
    dir.create_file("top.txt", b"0");
    dir.create_file("a/mid.txt", b"1");
    dir.create_file("a/b/deep.txt", b"2");
    dir.create_file("a/b/c/deeper.txt", b"3");

    let depth_of = |args: &[&str]| -> usize {
        let (stdout, _, success) = run_ffind(args, &dir.path);
        assert!(success);
        stdout.lines().count()
    };

    assert_eq!(depth_of(&["txt", "-m", "0"]), 0);
    assert_eq!(depth_of(&["txt", "-m", "1"]), 1);
    assert_eq!(depth_of(&["txt", "-m", "2"]), 2);
    assert_eq!(depth_of(&["txt", "-m", "3"]), 3);
    assert_eq!(depth_of(&["txt", "-m", "4"]), 4);

    let (stdout_m0, _, s0) = run_ffind(&["txt", "-m", "0"], &dir.path);
    assert!(s0);
    assert!(!stdout_m0.contains("top.txt"));

    let (stdout_m1, _, s1) = run_ffind(&["txt", "-m", "1"], &dir.path);
    assert!(s1);
    assert!(stdout_m1.contains("top.txt"));
    assert!(!stdout_m1.contains("mid.txt"));

    let (stdout_m2, _, s2) = run_ffind(&["txt", "-m", "2"], &dir.path);
    assert!(s2);
    assert!(stdout_m2.contains("mid.txt"));
    assert!(!stdout_m2.contains("deep.txt"));

    let (stdout_m3, _, s3) = run_ffind(&["txt", "-m", "3"], &dir.path);
    assert!(s3);
    assert!(stdout_m3.contains("deep.txt"));
    assert!(!stdout_m3.contains("deeper.txt"));
}

#[test]
fn test_min_depth_boundaries() {
    let dir = TempTestDir::new("min_depth");
    dir.create_file("top.txt", b"0");
    dir.create_file("a/mid.txt", b"1");

    let (stdout_min1, _, s1) = run_ffind(&["txt", "--min-depth", "1"], &dir.path);
    assert!(s1);
    assert!(
        stdout_min1.contains("top.txt"),
        "depth-1 entries pass min-depth 1"
    );
    assert!(stdout_min1.contains("mid.txt"));

    let (stdout_min2, _, s2) = run_ffind(&["txt", "--min-depth", "2"], &dir.path);
    assert!(s2);
    assert!(
        !stdout_min2.contains("top.txt"),
        "depth-1 entries fail min-depth 2"
    );
    assert!(stdout_min2.contains("mid.txt"));
}

#[test]
fn test_limit_with_exec() {
    let dir = TempTestDir::new("limit_exec");
    for i in 0..10 {
        dir.create_file(&format!("file_{:02}.txt", i), b"content");
    }

    let (stdout, _, success) = run_ffind(&["txt", "--limit", "2", "-X", "echo", "ran"], &dir.path);
    assert!(success);
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 2, "exec should honor --limit, got: {stdout}");
}

#[test]
fn test_summary_goes_to_stderr() {
    let dir = TempTestDir::new("summary");
    dir.create_file("a.txt", b"one");
    dir.create_file("b.txt", b"two");

    let (stdout, stderr, success) = run_ffind(&["--summary", "txt"], &dir.path);
    assert!(success);
    assert_eq!(stdout.lines().count(), 2, "stdout must stay pipeline-clean");
    assert!(stderr.contains("--- Summary ---"));
    assert!(stderr.contains("Total matches: 2"));
    assert!(stderr.contains("Files: 2"));
}

#[test]
fn test_print0_null_delimiter() {
    let dir = TempTestDir::new("print0");
    dir.create_file("one.txt", b"1");
    dir.create_file("two.txt", b"2");

    let bin = env!("CARGO_BIN_EXE_ffind");
    let output = Command::new(bin)
        .args(["txt", "-0"])
        .current_dir(&dir.path)
        .output()
        .expect("failed to execute ffind binary");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let fields: Vec<&str> = stdout.split('\0').filter(|f| !f.is_empty()).collect();
    assert_eq!(fields.len(), 2);
    assert!(fields.iter().all(|f| f.ends_with(".txt")));
}

#[test]
fn test_smart_ignores_and_hidden_defaults() {
    let dir = TempTestDir::new("ignores");
    dir.create_file("visible.txt", b"v");
    dir.create_file(".hidden.txt", b"h");
    dir.create_file("node_modules/pkg/index.js", b"j");

    let (stdout, _, success) = run_ffind(&[""], &dir.path);
    assert!(success);
    assert!(stdout.contains("visible.txt"));
    assert!(!stdout.contains(".hidden.txt"), "hidden by default");
    assert!(!stdout.contains("node_modules"), "smart-ignored by default");

    let (stdout_h, _, success_h) = run_ffind(&["-H", ""], &dir.path);
    assert!(success_h);
    assert!(stdout_h.contains(".hidden.txt"));
    assert!(
        !stdout_h.contains("node_modules"),
        "hidden flag bypasses hide, not ignore"
    );

    let (stdout_ni, _, success_ni) = run_ffind(&["--no-ignore", "-H", ""], &dir.path);
    assert!(success_ni);
    assert!(stdout_ni.contains(".hidden.txt"));
    assert!(stdout_ni.contains("node_modules"));
}

#[test]
fn test_sort_size_descending() {
    let dir = TempTestDir::new("sort_size");
    dir.create_file("small.txt", &[b'x'; 10]);
    dir.create_file("big.txt", &[b'x'; 1000]);
    dir.create_file("mid.txt", &[b'x'; 100]);

    let (stdout, _, success) = run_ffind(&["txt", "--sort", "size", "--json"], &dir.path);
    assert!(success);
    let sizes: Vec<u64> = stdout
        .lines()
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap()["size"]
                .as_u64()
                .unwrap()
        })
        .collect();
    let mut sorted_desc = sizes.clone();
    sorted_desc.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(sizes, sorted_desc);
    assert_eq!(*sizes.last().unwrap(), 10);
}

#[test]
fn test_exec_batch_single_invocation() {
    let dir = TempTestDir::new("exec_batch");
    dir.create_file("a.txt", b"1");
    dir.create_file("b.txt", b"2");

    let (stdout, _, success) = run_ffind(&["txt", "--exec-batch", "echo"], &dir.path);
    assert!(success);
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 1, "batch should run exactly one command");
    assert!(lines[0].contains("a.txt") && lines[0].contains("b.txt"));
}

#[test]
fn test_exec_batch_splits_large_argument_blocks() {
    let dir = TempTestDir::new("exec_batch_split");
    let long_name = "x".repeat(96);
    for index in 0..2000 {
        dir.create_file(&format!("{long_name}_{index:04}.txt"), b"x");
    }

    let (stdout, _, success) = run_ffind(&["txt", "--exec-batch", "echo"], &dir.path);
    assert!(success);
    let invocations = stdout.lines().filter(|line| !line.is_empty()).count();
    assert!(
        invocations > 1,
        "a large batch must be split into several invocations, got {invocations}"
    );
}

#[test]
fn test_sort_lines_descending() {
    let dir = TempTestDir::new("sort_lines");
    dir.create_file("one.txt", b"a\n");
    dir.create_file("five.txt", b"1\n2\n3\n4\n5\n");
    dir.create_file("ten.txt", b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n");

    let (stdout, _, success) = run_ffind(&["txt", "--sort", "lines", "--json"], &dir.path);
    assert!(success);
    let paths: Vec<String> = stdout
        .lines()
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap()["path"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(paths.len(), 3);
    assert!(paths[0].ends_with("ten.txt"), "got: {paths:?}");
    assert!(paths[1].ends_with("five.txt"));
    assert!(paths[2].ends_with("one.txt"));
}

#[test]
fn test_summary_total_lines() {
    let dir = TempTestDir::new("summary_lines");
    dir.create_file("a.txt", b"1\n2\n3\n");
    dir.create_file("b.txt", b"1\n2\n");
    dir.create_dir("sub");
    dir.create_file("sub/c.txt", b"1\n");

    let (stdout, stderr, success) = run_ffind(&["--lines", "--summary", "txt"], &dir.path);
    assert!(success);
    assert_eq!(stdout.lines().count(), 3);
    assert!(stderr.contains("Total lines: 6"), "stderr: {stderr}");

    let (stdout_noflag, stderr_noflag, success2) = run_ffind(&["--summary", "txt"], &dir.path);
    assert!(success2);
    assert!(
        !stderr_noflag.contains("Total lines"),
        "stderr: {stderr_noflag}"
    );
    assert_eq!(stdout_noflag.lines().count(), 3);
}

#[test]
fn test_lines_binary_files_report_zero() {
    let dir = TempTestDir::new("lines_binary");
    dir.create_file("text.txt", b"one\ntwo\n");
    dir.create_file("blob.bin", b"ab\0cd\0ef\ngh\n");
    dir.create_file("noeol.txt", b"single line without trailing newline");

    let (stdout, _, success) = run_ffind(&["--lines", "--json", ""], &dir.path);
    assert!(success);
    let records: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    let text = records
        .iter()
        .find(|r| r["path"].as_str().unwrap().ends_with("text.txt"))
        .unwrap();
    assert_eq!(text["lines"].as_u64(), Some(2));

    let blob = records
        .iter()
        .find(|r| r["path"].as_str().unwrap().ends_with("blob.bin"))
        .unwrap();
    assert_eq!(
        blob["lines"].as_u64(),
        Some(0),
        "binary files must report lines: 0 when --lines is on"
    );

    let noeol = records
        .iter()
        .find(|r| r["path"].as_str().unwrap().ends_with("noeol.txt"))
        .unwrap();
    assert_eq!(
        noeol["lines"].as_u64(),
        Some(0),
        "field must be present even when the count is 0 (wc -l semantics)"
    );
}

#[test]
fn test_lines_without_flag_stays_free() {
    let dir = TempTestDir::new("lines_free");
    dir.create_file("a.txt", b"1\n2\n");

    let (stdout, _, success) = run_ffind(&["--json", "txt"], &dir.path);
    assert!(success);
    let record: serde_json::Value = serde_json::from_str(stdout.lines().next().unwrap()).unwrap();
    assert!(
        record.get("lines").is_none(),
        "no line work without --lines"
    );
}

#[test]
fn test_exec_limit_exact_under_concurrency() {
    let dir = TempTestDir::new("limit_exec_race");
    for i in 0..200 {
        dir.create_file(&format!("f{:03}.txt", i), b"x");
    }

    let (stdout, _, success) = run_ffind(
        &["txt", "--limit", "3", "-j", "8", "-X", "echo", "ran"],
        &dir.path,
    );
    assert!(success);
    let count = stdout.lines().filter(|l| !l.is_empty()).count();
    assert_eq!(
        count, 3,
        "limit must be exact regardless of worker thread count, got: {stdout}"
    );
}

#[test]
fn test_empty_flag() {
    let dir = TempTestDir::new("empty");
    dir.create_file("empty.txt", b"");
    dir.create_file("full.txt", b"data");
    dir.create_dir("empty_dir");
    dir.create_dir("full_dir");
    dir.create_file("full_dir/x.txt", b"x");

    let (stdout, _, success) = run_ffind(&["--empty"], &dir.path);
    assert!(success);
    assert!(stdout.contains("empty.txt"));
    assert!(stdout.contains("empty_dir"));
    assert!(!stdout.contains("full.txt"));
    assert!(!stdout.contains("full_dir"));
}

#[test]
fn test_hash_json() {
    let dir = TempTestDir::new("hash");
    dir.create_file("a.bin", b"hello\n");
    dir.create_file("b.bin", b"hello\n");
    dir.create_file("c.bin", b"world\n");

    let (stdout, _, success) = run_ffind(&["--hash", "--json", "bin"], &dir.path);
    assert!(success);
    let records: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    let find = |suffix: &str| {
        records
            .iter()
            .find(|r| r["path"].as_str().unwrap().ends_with(suffix))
            .unwrap()
            .clone()
    };

    let a = find("a.bin");
    let b = find("b.bin");
    let c = find("c.bin");

    assert_eq!(a["crc32"].as_str(), Some("363a3020"));
    assert_eq!(a["crc32"], b["crc32"], "identical content must hash equal");
    assert_ne!(a["crc32"], c["crc32"]);

    let (stdout_noflag, _, success2) = run_ffind(&["--json", "bin"], &dir.path);
    assert!(success2);
    let record: serde_json::Value =
        serde_json::from_str(stdout_noflag.lines().next().unwrap()).unwrap();
    assert!(record.get("crc32").is_none(), "no hash work without --hash");

    let (_, _, success3) = run_ffind(&["--hash", "bin"], &dir.path);
    assert!(!success3, "--hash without --json must be rejected");
}

#[test]
fn test_hash_max_size_skips_large_files() {
    let dir = TempTestDir::new("hash_cap");
    dir.create_file("small.bin", &[b'x'; 6]);
    dir.create_file("big.bin", &[b'x'; 8]);

    let (stdout, _, success) = run_ffind(
        &["--hash", "--hash-max-size", "6", "--json", "bin"],
        &dir.path,
    );
    assert!(success);
    let records: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    let small = records
        .iter()
        .find(|r| r["path"].as_str().unwrap().ends_with("small.bin"))
        .unwrap();
    assert!(
        small.get("crc32").is_some(),
        "file within cap must be hashed"
    );

    let big = records
        .iter()
        .find(|r| r["path"].as_str().unwrap().ends_with("big.bin"))
        .unwrap();
    assert!(
        big.get("crc32").is_none(),
        "file above cap must not be hashed"
    );
}

#[test]
fn test_limit_exact_with_lines_streaming() {
    let dir = TempTestDir::new("limit_lines");
    for i in 0..50 {
        dir.create_file(&format!("f{:02}.txt", i), b"1\n2\n3\n");
    }

    let (stdout, _, success) = run_ffind(&["--lines", "--limit", "4", "--json", "txt"], &dir.path);
    assert!(success);
    let records: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        records.len(),
        4,
        "walker must stop at the limit, got: {}",
        records.len()
    );
    assert!(
        records.iter().all(|r| r["lines"].as_u64() == Some(3)),
        "every emitted record must carry its line count"
    );
}

#[test]
fn test_newer_older_than() {
    let dir = TempTestDir::new("time_cutoff");
    let old_path = dir.create_file("old.txt", b"old");
    let new_path = dir.create_file("new.txt", b"new");

    use std::fs::FileTimes;
    use std::time::{Duration, SystemTime};

    let now = SystemTime::now();
    let ten_days_ago = now - Duration::from_secs(10 * 86400);
    let one_hour_ago = now - Duration::from_secs(3600);

    let old_file = std::fs::File::options()
        .append(true)
        .open(&old_path)
        .unwrap();
    old_file
        .set_times(FileTimes::new().set_modified(ten_days_ago))
        .unwrap();
    let new_file = std::fs::File::options()
        .append(true)
        .open(&new_path)
        .unwrap();
    new_file
        .set_times(FileTimes::new().set_modified(one_hour_ago))
        .unwrap();

    let (stdout, _, success) = run_ffind(&["--older-than", "1d", "txt"], &dir.path);
    assert!(success);
    assert!(stdout.contains("old.txt"));
    assert!(!stdout.contains("new.txt"));

    let (stdout, _, success) = run_ffind(&["--newer-than", "1d", "txt"], &dir.path);
    assert!(success);
    assert!(stdout.contains("new.txt"));
    assert!(!stdout.contains("old.txt"));

    let (stdout, _, success) = run_ffind(&["--newer-than", "2020-01-01", "txt"], &dir.path);
    assert!(success);
    assert!(stdout.contains("old.txt") && stdout.contains("new.txt"));

    let (stdout, _, success) = run_ffind(&["--older-than", "2099-01-01", "txt"], &dir.path);
    assert!(success);
    assert!(stdout.contains("old.txt") && stdout.contains("new.txt"));

    let (stdout, _, success) = run_ffind(&["--newer-than", "2030-01-01", "txt"], &dir.path);
    assert!(success);
    assert!(stdout.is_empty());

    let (_, _, success) = run_ffind(&["--newer-than", "garbage"], &dir.path);
    assert!(!success, "invalid spec must fail loudly");
}

#[test]
fn test_tree_output() {
    let dir = TempTestDir::new("tree");
    dir.create_file("src/main.rs", b"a");
    dir.create_file("src/cli.rs", b"b");
    dir.create_file("docs/guide.md", b"c");
    dir.create_file("Cargo.toml", b"d");

    let (stdout, _, success) = run_ffind(&["--tree"], &dir.path);
    assert!(success);
    assert!(stdout.contains("├──"), "missing tee branch: {stdout}");
    assert!(stdout.contains("└──"), "missing last branch: {stdout}");
    assert!(stdout.contains("src/"));
    assert!(stdout.contains("docs/"), "ancestor dirs must be shown");
    assert!(stdout.contains("main.rs"));
    assert!(stdout.contains("Cargo.toml"));
    assert!(stdout.contains("│"), "nested files need vertical guides");

    let (stdout_md, _, success2) = run_ffind(&["--tree", "md"], &dir.path);
    assert!(success2);
    assert!(stdout_md.contains("docs/"));
    assert!(stdout_md.contains("guide.md"));
    assert!(!stdout_md.contains("main.rs"));
}

#[test]
fn test_owner_filter() {
    let dir = TempTestDir::new("owner");
    dir.create_file("mine.txt", b"x");
    dir.create_file("sub/nested.txt", b"y");

    let uid = fs::metadata(dir.path.join("mine.txt")).unwrap().uid();

    let (stdout, _, success) = run_ffind(&["--owner", &uid.to_string()], &dir.path);
    assert!(success);
    assert!(
        stdout.contains("mine.txt"),
        "uid {uid} must match own files: {stdout}"
    );
    assert!(stdout.contains("nested.txt"));

    let (stdout, _, success) = run_ffind(&["--owner", "99999"], &dir.path);
    assert!(success);
    assert!(stdout.is_empty(), "nobody owns files here: {stdout}");

    let (stdout, _, success) = run_ffind(&["--owner", "0,99999"], &dir.path);
    assert!(success);
    assert!(
        stdout.is_empty(),
        "uid list without the owner must not match: {stdout}"
    );

    let (stdout, _, success) = run_ffind(&["--json", "--owner", &uid.to_string()], &dir.path);
    assert!(success);
    assert!(
        stdout.contains(&format!("\"uid\":{uid}")),
        "json must carry uid: {stdout}"
    );

    let (_, stderr, success) = run_ffind(&["--owner", "no_such_user_ffind"], &dir.path);
    assert!(!success);
    assert!(
        stderr.contains("unknown user"),
        "bad name must fail loudly: {stderr}"
    );
}

#[test]
fn test_exec_failure_is_reported() {
    let dir = TempTestDir::new("exec_failure");
    dir.create_file("a.txt", b"x");

    let (_, stderr, success) = run_ffind(&["txt", "-X", "false"], &dir.path);
    assert!(!success, "a failing -X command must exit non-zero");
    assert!(
        stderr.contains("command exited"),
        "failure details must reach stderr: {stderr}"
    );

    let (_, stderr, success) = run_ffind(&["txt", "-X", "no-such-command-ffind"], &dir.path);
    assert!(!success, "a missing command must exit non-zero");
    assert!(
        stderr.contains("failed to execute"),
        "missing command must be reported: {stderr}"
    );
}

#[test]
fn test_summary_with_exec() {
    let dir = TempTestDir::new("summary_exec");
    dir.create_file("a.txt", b"1");
    dir.create_file("b.txt", b"22");

    let (stdout, stderr, success) = run_ffind(&["--summary", "txt", "-X", "true"], &dir.path);
    assert!(success);
    assert!(stdout.is_empty(), "exec mode must not print paths");
    assert!(
        stderr.contains("Total matches: 2"),
        "summary must count executed matches: {stderr}"
    );
    assert!(stderr.contains("Files: 2"), "stderr: {stderr}");
}

#[test]
fn test_json_handles_non_utf8_names() {
    let dir = TempTestDir::new("non_utf8");
    let bad_name = dir
        .path
        .join(std::ffi::OsString::from_vec(b"bad\xffname.txt".to_vec()));
    let mut file = File::create(&bad_name).unwrap();
    file.write_all(b"x").unwrap();

    let (stdout, _, success) = run_ffind(&["--json", "txt"], &dir.path);
    assert!(success, "non-UTF-8 names must not abort JSON output");
    assert!(!stdout.is_empty());

    for line in stdout.lines() {
        let parsed: serde_json::Value =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("invalid JSON {line:?}: {e}"));
        assert!(parsed["path"].as_str().unwrap().ends_with("name.txt"));
    }
}

#[test]
fn test_threads_zero_rejected() {
    let dir = TempTestDir::new("threads_zero");
    dir.create_file("a.txt", b"x");

    let (_, stderr, success) = run_ffind(&["txt", "-j", "0"], &dir.path);
    assert!(!success, "zero worker threads must be rejected");
    assert!(stderr.contains("--threads"), "stderr: {stderr}");
}

#[test]
fn test_max_depth_zero_prints_start_point() {
    let dir = TempTestDir::new("maxdepth_zero");
    dir.create_file("top.txt", b"x");

    let (stdout, _, success) = run_ffind(&["-m", "0"], &dir.path);
    assert!(success);
    assert_eq!(stdout.trim(), ".", "got: {stdout:?}");

    let (stdout, _, success) = run_ffind(&["top", "-m", "0"], &dir.path);
    assert!(success);
    assert!(
        stdout.is_empty(),
        "the start point must still respect the pattern: {stdout:?}"
    );
}

#[test]
fn test_write_errors_are_reported_in_collector_mode() {
    let full = Path::new("/dev/full");
    if !full.exists() {
        return;
    }

    let dir = TempTestDir::new("write_error");
    dir.create_file("a.txt", b"x");

    let bin = env!("CARGO_BIN_EXE_ffind");
    let output = Command::new(bin)
        .args(["--sort", "name", "txt"])
        .current_dir(&dir.path)
        .stdout(File::create(full).unwrap())
        .stderr(Stdio::piped())
        .output()
        .expect("failed to execute ffind binary");

    assert!(
        !output.status.success(),
        "write errors in collector mode must exit non-zero"
    );
}

#[test]
fn test_plain_directory_name_is_a_pattern() {
    let dir = TempTestDir::new("plain_dir_pattern");
    dir.create_dir("docs");
    dir.create_file("docs/guide.md", b"c");

    let (stdout, _, success) = run_ffind(&["docs"], &dir.path);
    assert!(success);
    assert_eq!(
        stdout.trim(),
        "./docs",
        "a bare word must stay a pattern even when a directory has that name"
    );

    let (stdout, _, success) = run_ffind(&["./docs"], &dir.path);
    assert!(success);
    assert!(
        stdout.contains("guide.md"),
        "an explicit path must be searched as a directory: {stdout}"
    );
}

#[test]
fn test_json_and_exec_conflict() {
    let dir = TempTestDir::new("json_exec_conflict");
    dir.create_file("a.txt", b"x");

    let (_, _, success) = run_ffind(&["--json", "txt", "-X", "echo"], &dir.path);
    assert!(!success, "--json with -X must be rejected");
}

#[test]
fn test_matching_modes_conflict() {
    let dir = TempTestDir::new("matching_mode_conflict");
    dir.create_file("foo", b"x");

    for conflicting in [
        &["--exact", "--glob", "foo"][..],
        &["--regex", "--fuzzy", "foo"][..],
        &["--glob", "--regex", "foo"][..],
    ] {
        let (_, stderr, success) = run_ffind(conflicting, &dir.path);
        assert!(!success, "conflicting modes were accepted: {conflicting:?}");
        assert!(
            stderr.contains("cannot be used with"),
            "unexpected clap error: {stderr}"
        );
    }
}

#[test]
fn test_tree_file_root_has_no_trailing_slash() {
    let dir = TempTestDir::new("tree_file_root");
    dir.create_file("a.txt", b"x");

    let (stdout, _, success) = run_ffind(&["--tree", "./a.txt"], &dir.path);
    assert!(success);
    assert_eq!(
        stdout.trim_end(),
        "a.txt",
        "a file root is not a directory: {stdout:?}"
    );
}

#[test]
fn test_tree_prints_unnamed_roots_verbatim() {
    let dir = TempTestDir::new("tree_unnamed_roots");

    let (stdout, _, success) = run_ffind(&["--tree", "-m", "0", ".."], &dir.path);
    assert!(success);
    assert_eq!(stdout.trim_end(), "..", "got: {stdout:?}");

    let (stdout, _, success) = run_ffind(&["--tree", "-m", "0", "/"], &dir.path);
    assert!(success);
    assert_eq!(stdout.trim_end(), "/", "got: {stdout:?}");
}

#[test]
fn test_exec_batch_expands_all_placeholders() {
    let dir = TempTestDir::new("exec_batch_placeholders");
    dir.create_file("a.txt", b"x");
    dir.create_file("sub/b.txt", b"y");

    let (stdout, _, success) = run_ffind(
        &["txt", "--exec-batch", "echo", "[{/}]", "[{/.}]", "[{//}]"],
        &dir.path,
    );
    assert!(success);
    assert!(stdout.contains("[a.txt]"), "got: {stdout:?}");
    assert!(stdout.contains("[b.txt]"), "got: {stdout:?}");
    assert!(stdout.contains("[a]"), "got: {stdout:?}");
    assert!(stdout.contains("[b]"), "got: {stdout:?}");
    assert!(
        !stdout.contains('{'),
        "placeholders must never reach the command literally: {stdout:?}"
    );
}

#[test]
fn test_long_output_shows_special_permission_bits() {
    let dir = TempTestDir::new("special_modes");
    let path = dir.create_file("setuid.txt", b"x");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o4755)).unwrap();

    let (stdout, _, success) = run_ffind(&["-l", "setuid.txt"], &dir.path);
    assert!(success);
    assert!(
        stdout.contains("rws"),
        "setuid bit must be rendered as s: {stdout:?}"
    );
}

#[test]
fn test_tree_survives_closed_stdout() {
    let dir = TempTestDir::new("tree_closed_stdout");
    dir.create_file("a.txt", b"x");

    let status = run_ffind_with_closed_stdout(&["--tree"], &dir.path);
    assert!(
        status.success(),
        "a closed pipe is a normal early exit, not an error"
    );
}

#[test]
fn test_json_survives_closed_stdout() {
    let dir = TempTestDir::new("json_closed_stdout");
    dir.create_file("a.txt", b"x");

    let status = run_ffind_with_closed_stdout(&["--json", "txt"], &dir.path);
    assert!(
        status.success(),
        "a closed pipe must not abort JSON streaming"
    );
}

#[test]
fn test_blocked_stdout_does_not_deadlock_when_pipe_fills() {
    use std::os::unix::io::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;
    use std::thread;
    use std::time::{Duration, Instant};

    let dir = TempTestDir::new("blocked_stdout_deadlock");
    for index in 0..12000 {
        dir.create_file(&format!("match_{index:05}.txt"), b"x");
    }

    let mut fds = [0i32; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    let read_end = unsafe { File::from_raw_fd(fds[0]) };
    let write_end = unsafe { File::from_raw_fd(fds[1]) };
    let capacity = unsafe { libc::fcntl(read_end.as_raw_fd(), libc::F_GETPIPE_SZ) } as usize;

    let mut command = Command::new(env!("CARGO_BIN_EXE_ffind"));
    command
        .args(["--json", "txt"])
        .current_dir(&dir.path)
        .stdout(Stdio::from(write_end))
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut child = command.spawn().expect("failed to spawn ffind");

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            child.try_wait().expect("wait failed").is_none(),
            "ffind exited before it could block on stdout"
        );
        let mut available: libc::c_int = 0;
        unsafe {
            libc::ioctl(read_end.as_raw_fd(), libc::FIONREAD, &mut available);
        }
        if available as usize >= capacity {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ffind never filled the stdout pipe"
        );
        thread::sleep(Duration::from_millis(10));
    }

    drop(read_end);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().expect("wait failed") {
            assert!(status.success(), "ffind failed: {status}");
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("ffind deadlocked after stdout was closed");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn test_completions_survive_closed_stdout() {
    let dir = TempTestDir::new("completions_closed_stdout");

    let status = run_ffind_with_closed_stdout(&["--generate-completions", "bash"], &dir.path);
    assert!(
        status.success(),
        "a closed pipe must not panic while writing completions"
    );
}

#[test]
fn test_unreadable_directory_returns_an_error() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    let dir = TempTestDir::new("unreadable_directory");
    let blocked = dir.create_dir("blocked");
    dir.create_file("blocked/secret.txt", b"secret");
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o0)).unwrap();

    let (_, stderr, success) = run_ffind(&["secret"], &dir.path);
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();

    assert!(!success, "partial results must not look successful");
    assert!(
        stderr.contains("failed to open directory"),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("blocked"), "missing failing path: {stderr}");
}

#[test]
fn test_newer_than_excludes_exact_cutoff() {
    use std::fs::FileTimes;
    use std::time::{Duration, UNIX_EPOCH};

    let dir = TempTestDir::new("exact_time_cutoff");
    let equal = dir.create_file("equal.txt", b"x");
    let after = dir.create_file("after.txt", b"x");
    let cutoff = UNIX_EPOCH + Duration::from_secs(1_577_836_800);
    File::options()
        .append(true)
        .open(equal)
        .unwrap()
        .set_times(FileTimes::new().set_modified(cutoff))
        .unwrap();
    File::options()
        .append(true)
        .open(after)
        .unwrap()
        .set_times(FileTimes::new().set_modified(cutoff + Duration::from_secs(1)))
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ffind"))
        .args(["--newer-than", "2020-01-01", "-t", "f", "txt"])
        .current_dir(&dir.path)
        .env("TZ", "UTC")
        .output()
        .expect("failed to execute ffind binary");
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("after.txt"), "stdout: {stdout}");
    assert!(!stdout.contains("equal.txt"), "stdout: {stdout}");
}

#[test]
fn test_exec_preserves_non_utf8_paths() {
    let dir = TempTestDir::new("exec_non_utf8");
    let name = OsString::from_vec(b"bad-\xff.txt".to_vec());
    File::create(dir.path.join(name)).unwrap();

    let (_, stderr, success) = run_ffind(&["txt", "-X", "test", "-f", "{}"], &dir.path);
    assert!(success, "single exec received a corrupted path: {stderr}");

    let (_, stderr, success) = run_ffind(&["txt", "--exec-batch", "test", "-f", "{}"], &dir.path);
    assert!(success, "batch exec received a corrupted path: {stderr}");
}

#[test]
fn test_tree_preserves_distinct_non_utf8_names() {
    let dir = TempTestDir::new("tree_non_utf8");
    let names = [b"bad-\xfe.txt".to_vec(), b"bad-\xff.txt".to_vec()];
    for name in &names {
        File::create(dir.path.join(OsString::from_vec(name.clone()))).unwrap();
    }

    let output = Command::new(env!("CARGO_BIN_EXE_ffind"))
        .args(["--tree", "txt"])
        .current_dir(&dir.path)
        .output()
        .expect("failed to execute ffind binary");
    assert!(output.status.success());
    assert_eq!(
        output.stdout.iter().filter(|&&byte| byte == b'\n').count(),
        3
    );
    for name in names {
        assert!(
            output
                .stdout
                .windows(name.len())
                .any(|window| window == name),
            "tree omitted or corrupted {name:?}: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn test_virtual_filesystems_skipped_when_cwd_is_root() {
    if !Path::new("/proc").exists() {
        return;
    }

    let (stdout, _, success) = run_ffind(&["-m", "1", "-t", "d"], Path::new("/"));
    assert!(success);
    for name in ["proc", "sys", "dev", "run"] {
        assert!(
            !stdout.lines().any(|line| line == format!("./{name}")),
            "{name} must be skipped when the start point is the filesystem root: {stdout}"
        );
    }
}

#[test]
fn test_no_smart_ignore_keeps_gitignore_support() {
    let dir = TempTestDir::new("no_smart_ignore");
    dir.create_file("visible.txt", b"v");
    dir.create_file("target/artifact.txt", b"a");
    dir.create_file("ignored.txt", b"i");
    dir.create_file(".gitignore", b"ignored.txt\n");

    let (stdout, _, success) = run_ffind(&["txt"], &dir.path);
    assert!(success);
    assert!(!stdout.contains("target/artifact.txt"));
    assert!(!stdout.contains("ignored.txt"));

    let (stdout_no_smart, _, success_no_smart) =
        run_ffind(&["--no-smart-ignore", "txt"], &dir.path);
    assert!(success_no_smart);
    assert!(stdout_no_smart.contains("target/artifact.txt"));
    assert!(
        !stdout_no_smart.contains("ignored.txt"),
        ".gitignore must still apply with --no-smart-ignore"
    );
}

#[test]
fn test_size_filter_only_matches_regular_files() {
    let dir = TempTestDir::new("size_files_only");
    dir.create_file("small.txt", &[b'x'; 10]);
    dir.create_dir("a_directory");

    let (stdout, _, success) = run_ffind(&["--size", "-1K", ""], &dir.path);
    assert!(success);
    assert!(stdout.contains("small.txt"));
    assert!(
        !stdout.contains("a_directory"),
        "directories must not satisfy --size: {stdout}"
    );
}

#[test]
fn test_empty_exclude_is_rejected() {
    let dir = TempTestDir::new("empty_exclude");

    let (_, stderr, success) = run_ffind(&["-E", "", ""], &dir.path);
    assert!(!success);
    assert!(!stderr.is_empty());
}

#[test]
fn test_empty_owner_is_rejected() {
    let dir = TempTestDir::new("empty_owner");

    let (_, stderr, success) = run_ffind(&["--owner", ","], &dir.path);
    assert!(!success);
    assert!(stderr.contains("--owner"));
}

#[test]
fn test_reverse_requires_sort() {
    let dir = TempTestDir::new("reverse_requires_sort");

    let (_, stderr, success) = run_ffind(&["-R", ""], &dir.path);
    assert!(!success);
    assert!(stderr.contains("--reverse"));
}

#[test]
fn test_depths_out_of_order_are_rejected() {
    let dir = TempTestDir::new("depth_order");

    let (_, stderr, success) = run_ffind(&["--min-depth", "3", "--max-depth", "1"], &dir.path);
    assert!(!success);
    assert!(stderr.contains("--min-depth"));
}

#[test]
fn test_long_and_json_conflict() {
    let dir = TempTestDir::new("long_json_conflict");

    let (_, stderr, success) = run_ffind(&["-l", "--json", ""], &dir.path);
    assert!(!success);
    assert!(stderr.contains("--json"));
}

#[test]
fn test_full_path_matching() {
    let dir = TempTestDir::new("full_path");
    dir.create_file("src/deep/file.rs", b"x");
    dir.create_file("src/deep/readme.md", b"y");
    dir.create_file("other/file.rs", b"z");

    let (stdout, _, success) = run_ffind(&["-p", "-t", "f", "src/deep", "."], &dir.path);
    assert!(success);
    assert!(stdout.contains("./src/deep/file.rs"), "{stdout}");
    assert!(stdout.contains("./src/deep/readme.md"), "{stdout}");
    assert!(!stdout.contains("other/file.rs"), "{stdout}");

    let (stdout_no_path, _, success_no_path) = run_ffind(&["src/deep", "."], &dir.path);
    assert!(success_no_path);
    assert!(stdout_no_path.trim().is_empty(), "{stdout_no_path}");

    let (stdout_glob, _, success_glob) =
        run_ffind(&["-p", "-g", "src/deep/*.rs", "src"], &dir.path);
    assert!(success_glob);
    assert!(stdout_glob.contains("src/deep/file.rs"), "{stdout_glob}");
    assert!(!stdout_glob.contains("src/deep/readme.md"), "{stdout_glob}");

    let (stdout_fuzzy, _, success_fuzzy) =
        run_ffind(&["-p", "-z", "-t", "f", "srcdp", "."], &dir.path);
    assert!(success_fuzzy);
    assert!(
        stdout_fuzzy.contains("./src/deep/file.rs"),
        "{stdout_fuzzy}"
    );
}

#[test]
fn test_multiple_type_filters() {
    let dir = TempTestDir::new("multi_type");
    dir.create_file("file.txt", b"x");
    dir.create_dir("sub");
    symlink("file.txt", dir.path.join("link")).unwrap();

    let (stdout, _, success) = run_ffind(&["-t", "f,d", ""], &dir.path);
    assert!(success);
    assert!(stdout.contains("file.txt"), "{stdout}");
    assert!(stdout.contains("sub"), "{stdout}");
    assert!(!stdout.contains("link"), "{stdout}");

    let (stdout, _, success) = run_ffind(&["-t", "d", "-t", "l", ""], &dir.path);
    assert!(success);
    assert!(stdout.contains("sub"), "{stdout}");
    assert!(stdout.contains("link"), "{stdout}");
    assert!(!stdout.contains("file.txt"), "{stdout}");
}

#[test]
fn test_ignore_file_rules() {
    let dir = TempTestDir::new("ignore_file");
    dir.create_file("keep.txt", b"keep");
    dir.create_file("skip.log", b"skip");
    dir.create_file("important.log", b"important");
    dir.create_file("nested/skip.log", b"nested skip");
    dir.create_file("rules.ignore", b"*.log\n!important.log\n");

    let (stdout, _, success) = run_ffind(&["--ignore-file", "rules.ignore", ""], &dir.path);
    assert!(success);
    assert!(stdout.contains("keep.txt"), "{stdout}");
    assert!(stdout.contains("important.log"), "{stdout}");
    assert!(!stdout.contains("skip.log"), "{stdout}");
    assert!(!stdout.contains("nested/skip.log"), "{stdout}");

    let (stdout_no_ignore, _, success_no_ignore) = run_ffind(
        &["--no-ignore", "--ignore-file", "rules.ignore", ""],
        &dir.path,
    );
    assert!(success_no_ignore);
    assert!(
        stdout_no_ignore.contains("important.log"),
        "{stdout_no_ignore}"
    );
    assert!(
        !stdout_no_ignore.contains("skip.log"),
        "explicit --ignore-file must still apply with --no-ignore: {stdout_no_ignore}"
    );

    let (_, stderr, success_missing) =
        run_ffind(&["--ignore-file", "missing.ignore", ""], &dir.path);
    assert!(!success_missing);
    assert!(stderr.contains("cannot read ignore file"), "{stderr}");
}

#[test]
fn test_hash_algorithm_sha256() {
    let dir = TempTestDir::new("hash_sha256");
    dir.create_file("a.txt", b"hello\n");
    dir.create_file("b.txt", b"hello\n");
    dir.create_file("c.txt", b"world\n");

    let (stdout, _, success) = run_ffind(
        &["--hash", "--hash-algo", "sha256", "--json", "txt"],
        &dir.path,
    );
    assert!(success);
    let records: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    let find = |suffix: &str| {
        records
            .iter()
            .find(|r| r["path"].as_str().unwrap().ends_with(suffix))
            .unwrap()
            .clone()
    };
    let a = find("a.txt");
    let b = find("b.txt");
    let c = find("c.txt");
    assert_eq!(
        a["sha256"].as_str(),
        Some("5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03")
    );
    assert_eq!(a["sha256"], b["sha256"]);
    assert_ne!(a["sha256"], c["sha256"]);
    assert!(
        a.get("crc32").is_none(),
        "sha256 mode should not emit crc32"
    );

    let (_, stderr, success_missing) = run_ffind(&["--hash-algo", "sha256", "txt"], &dir.path);
    assert!(!success_missing);
    assert!(stderr.contains("--hash-algo"), "{stderr}");

    let (stdout_crc, _, success_crc) = run_ffind(
        &["--hash", "--hash-algo", "crc32", "--json", "txt"],
        &dir.path,
    );
    assert!(success_crc);
    let record: serde_json::Value =
        serde_json::from_str(stdout_crc.lines().next().unwrap()).unwrap();
    assert!(record.get("crc32").is_some());
    assert!(record.get("sha256").is_none());
}

#[test]
fn test_pattern_with_slash_uses_explicit_path() {
    let dir = TempTestDir::new("slash_pattern");
    dir.create_file("src/main.rs", b"x");
    dir.create_file("other/main.rs", b"y");

    let (stdout, _, success) = run_ffind(&["-p", "src/main", "."], &dir.path);
    assert!(success);
    assert!(stdout.contains("./src/main.rs"), "{stdout}");
    assert!(!stdout.contains("other/main.rs"), "{stdout}");
}

#[test]
fn test_symlink_follow_nested_and_mutual_cycles_terminate() {
    let dir = TempTestDir::new("symlink_cycles_nested");
    let a = dir.create_dir("a");
    let b = dir.create_dir("a/b");
    dir.create_file("a/b/deep_target.txt", b"target");
    symlink(&a, b.join("to_a")).unwrap();
    symlink(&b, a.join("self_b")).unwrap();
    symlink(".", b.join("self_dot")).unwrap();

    let (stdout, _, success) = run_ffind(&["-L", "deep_target.txt"], &dir.path);
    assert!(success);
    assert!(stdout.contains("deep_target.txt"), "{stdout}");
}

fn run_ffind_with_stdin(args: &[&str], cwd: &Path, input: &[u8]) -> (String, String, bool) {
    let bin = env!("CARGO_BIN_EXE_ffind");
    let mut child = Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to execute ffind binary");
    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(input)
        .expect("write stdin");
    let output = child.wait_with_output().expect("wait for ffind");
    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.success(),
    )
}

#[test]
fn test_files_from_reads_relative_roots() {
    let dir = TempTestDir::new("files_from_roots");
    dir.create_file("alpha/hit.txt", b"a");
    dir.create_file("beta/hit.txt", b"b");
    dir.create_file("gamma/miss.txt", b"c");
    fs::write(dir.path.join("roots.txt"), b"alpha\r\n\nbeta\r\n").unwrap();

    let (stdout, stderr, success) = run_ffind(&["--files-from", "roots.txt", "hit"], &dir.path);
    assert!(success, "{stderr}");
    let mut lines: Vec<&str> = stdout.lines().collect();
    lines.sort();
    assert_eq!(lines, vec!["alpha/hit.txt", "beta/hit.txt"]);
}

#[test]
fn test_files_from_reads_stdin() {
    let dir = TempTestDir::new("files_from_stdin");
    dir.create_file("alpha/hit.txt", b"a");
    dir.create_file("beta/hit.txt", b"b");
    dir.create_file("gamma/hit.txt", b"c");

    let (stdout, stderr, success) =
        run_ffind_with_stdin(&["--files-from", "-", "hit"], &dir.path, b"alpha\nbeta\n");
    assert!(success, "{stderr}");
    let mut lines: Vec<&str> = stdout.lines().collect();
    lines.sort();
    assert_eq!(lines, vec!["alpha/hit.txt", "beta/hit.txt"]);
}

#[test]
fn test_files_from_nul_separated_roots_keep_newlines() {
    let dir = TempTestDir::new("files_from_nul");
    dir.create_file("alpha/hit.txt", b"a");
    dir.create_file("odd\nname/inside.txt", b"b");
    fs::write(dir.path.join("roots.nul"), b"alpha\0odd\nname\0").unwrap();

    let (stdout, stderr, success) = run_ffind(&["--files-from", "roots.nul", "txt"], &dir.path);
    assert!(success, "{stderr}");
    assert!(stdout.contains("alpha/hit.txt"), "{stdout:?}");
    assert!(stdout.contains("odd\nname/inside.txt"), "{stdout:?}");
}

#[test]
fn test_files_from_mixed_file_and_directory_roots() {
    let dir = TempTestDir::new("files_from_mixed");
    dir.create_file("single.txt", b"a");
    dir.create_file("tree/nested.txt", b"b");
    dir.create_file("tree/skip.bin", b"c");
    fs::write(dir.path.join("roots.txt"), b"single.txt\ntree\n").unwrap();

    let (stdout, stderr, success) = run_ffind(&["--files-from", "roots.txt", "txt"], &dir.path);
    assert!(success, "{stderr}");
    let mut lines: Vec<&str> = stdout.lines().collect();
    lines.sort();
    assert_eq!(lines, vec!["single.txt", "tree/nested.txt"]);
}

#[test]
fn test_files_from_empty_list_returns_no_matches() {
    let dir = TempTestDir::new("files_from_empty");
    dir.create_file("a.txt", b"a");
    fs::write(dir.path.join("roots.txt"), b"\n\r\n").unwrap();

    let (stdout, stderr, success) = run_ffind(&["--files-from", "roots.txt", "txt"], &dir.path);
    assert!(success, "{stderr}");
    assert!(stdout.is_empty(), "unexpected output: {stdout:?}");
}

#[test]
fn test_files_from_absolute_paths_and_max_depth_zero() {
    let dir = TempTestDir::new("files_from_abs_depth");
    dir.create_file("alpha/hit.txt", b"a");
    dir.create_file("beta/hit.txt", b"b");
    fs::write(dir.path.join("roots.txt"), b"alpha\nbeta\n").unwrap();

    let (stdout, stderr, success) =
        run_ffind(&["--files-from", "roots.txt", "-a", "hit"], &dir.path);
    assert!(success, "{stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{stdout:?}");
    for line in lines {
        assert!(line.starts_with('/'), "{line}");
        assert!(line.ends_with("/hit.txt"), "{line}");
    }

    let (stdout, stderr, success) = run_ffind(
        &["--files-from", "roots.txt", "--max-depth", "0"],
        &dir.path,
    );
    assert!(success, "{stderr}");
    let mut lines: Vec<&str> = stdout.lines().collect();
    lines.sort();
    assert_eq!(lines, vec!["alpha", "beta"]);
}

#[test]
fn test_files_from_missing_file_fails() {
    let dir = TempTestDir::new("files_from_missing");
    dir.create_file("a.txt", b"a");

    let (_, stderr, success) = run_ffind(&["--files-from", "missing.list", "txt"], &dir.path);
    assert!(!success);
    assert!(stderr.contains("cannot read files-from"), "{stderr}");
}

#[test]
fn test_files_from_conflicts_with_explicit_path_and_tree() {
    let dir = TempTestDir::new("files_from_conflicts");
    dir.create_file("alpha/hit.txt", b"a");
    fs::write(dir.path.join("roots.txt"), b"alpha\n").unwrap();

    let (_, stderr, success) = run_ffind(&["--files-from", "roots.txt", "hit", "alpha"], &dir.path);
    assert!(!success);
    assert!(
        stderr.contains("cannot be used with") || stderr.contains("--files-from"),
        "{stderr}"
    );

    let (_, stderr, success) =
        run_ffind(&["--files-from", "roots.txt", "--tree", "hit"], &dir.path);
    assert!(!success);
    assert!(
        stderr.contains("cannot be used with") || stderr.contains("--files-from"),
        "{stderr}"
    );
}

#[test]
fn test_smart_ignores_filesystem_metadata_dirs() {
    let dir = TempTestDir::new("smart_fs_metadata");
    dir.create_file("workspace.txt", b"keep");
    dir.create_file("lost+found/orphan.txt", b"x");
    dir.create_file("$RECYCLE.BIN/old.txt", b"x");
    dir.create_file("System Volume Information/tracking.txt", b"x");
    dir.create_file("$Extend/metadata.txt", b"x");

    let (stdout, stderr, success) = run_ffind(&["txt"], &dir.path);
    assert!(success, "{stderr}");
    assert!(stdout.contains("workspace.txt"), "{stdout}");
    for ignored in [
        "lost+found",
        "$RECYCLE.BIN",
        "System Volume Information",
        "$Extend",
    ] {
        assert!(
            !stdout.contains(ignored),
            "{ignored} should be ignored: {stdout}"
        );
    }

    let (stdout_all, stderr_all, success_all) = run_ffind(&["--no-smart-ignore", "txt"], &dir.path);
    assert!(success_all, "{stderr_all}");
    assert!(stdout_all.contains("workspace.txt"));
    assert!(stdout_all.contains("old.txt"));
    assert!(stdout_all.contains("tracking.txt"));
    assert!(stdout_all.contains("orphan.txt"));
    assert!(stdout_all.contains("metadata.txt"));
}

#[test]
fn test_stream_fuzzy_keeps_scores_and_limit() {
    let dir = TempTestDir::new("stream_fuzzy");
    for i in 0..20 {
        dir.create_file(&format!("file_{i:02}.txt"), b"x");
    }

    let (stdout, _, success) = run_ffind(&["--json", "--fuzzy", "--stream", "txt"], &dir.path);
    assert!(success);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 20, "{stdout}");
    for line in &lines {
        let record: serde_json::Value = serde_json::from_str(line).unwrap();
        assert!(record["score"].as_i64().unwrap_or(0) > 0, "{line}");
    }

    let (limited, _, success) =
        run_ffind(&["--stream", "--fuzzy", "--limit", "3", "txt"], &dir.path);
    assert!(success);
    assert_eq!(limited.lines().count(), 3, "{limited}");
}

#[test]
fn test_stream_conflicts_with_collection_modes() {
    let dir = TempTestDir::new("stream_conflicts");
    dir.create_file("sample.txt", b"x");

    for args in [
        &["--stream", "--sort", "name", "txt"][..],
        &["--stream", "--tree", "txt"][..],
        &["--stream", "--exec-batch", "echo", "txt"][..],
        &["--stream", "--reverse", "-z", "txt"][..],
    ] {
        let (_, _, success) = run_ffind(args, &dir.path);
        assert!(!success, "args must be rejected: {args:?}");
    }
}
