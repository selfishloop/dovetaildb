use std::process::{Command, Stdio};

#[test]
fn cli_help_and_short_h_exit_zero_and_create_zero_files() {
    let bin = env!("CARGO_BIN_EXE_dovetail-cli");
    for flag in ["--help", "-h", "--version", "-V"] {
        let dir = std::env::temp_dir().join(format!(
            "dovetail_cli_flag_test_{}_{}",
            std::process::id(),
            flag.trim_start_matches('-')
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let out = Command::new(bin)
            .arg(flag)
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .expect("failed to execute dovetail-cli");

        assert!(
            out.status.success(),
            "flag {} failed with status {:?}, stderr={}",
            flag,
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            !stdout.trim().is_empty(),
            "flag {} produced empty stdout",
            flag
        );
        if flag == "--help" || flag == "-h" {
            assert!(
                stdout.contains("USAGE:") && stdout.contains("--help"),
                "expected help text for {}, got: {}",
                flag,
                stdout
            );
        }

        let created: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            created.is_empty(),
            "flag {} created unexpected files: {:?}",
            flag,
            created
        );
    }
}
