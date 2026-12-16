use std::process::Command;

#[test]
fn noninteractive_cancel_and_delete_require_confirmation_before_login() {
    for command in ["cancel", "rm"] {
        let result = Command::new(env!("CARGO_BIN_EXE_relay"))
            .args([command, "j_10"])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&result.stderr).contains("--yes"));
    }
}

#[test]
fn job_commands_reject_file_ids_before_login() {
    for command in ["pause", "resume", "cancel"] {
        let result = Command::new(env!("CARGO_BIN_EXE_relay"))
            .args([command, "f_10"])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&result.stderr).contains("任务 ID"));
    }
}
