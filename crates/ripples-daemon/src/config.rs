pub use ripples_ipc::config::*;

use ripples_core::exclude::GlobalPattern;
use ripples_core::model::Direction;

pub fn direction(d: SyncDirection) -> Direction {
    match d {
        SyncDirection::Bidirectional => Direction::Both,
        SyncDirection::UploadOnly => Direction::UploadOnly,
        SyncDirection::DownloadOnly => Direction::DownloadOnly,
    }
}

pub fn effective_patterns(p: &CustomExcludePatterns) -> Vec<GlobalPattern> {
    DEFAULT_EXCLUDE_PATTERNS
        .iter()
        .filter(|(d, _)| !p.removed_defaults.iter().any(|r| r == d))
        .map(|(d, a)| GlobalPattern { pattern: d.to_string(), auto_removable: *a })
        .chain(p.added.iter().map(|x| GlobalPattern { pattern: x.pattern.clone(), auto_removable: x.auto_removable }))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_0_1() {
        let c = AppConfig::default();
        assert_eq!(c.max_file_size_bytes, DEFAULT_MAX_FILE_SIZE_BYTES);
        assert!(c.move_deleted_to_trash && c.pause_on_metered && c.pause_on_power_save_mode && c.tray_enabled && c.apply_server_theming);
        assert!(!c.launch_on_startup && !c.tray_icon_dark);
        assert_eq!(c.remote_poll_interval_secs(), 300);
    }

    #[test]
    fn reads_0_1_config() {
        let json = r#"{
          "active_account_id": "direct-1",
          "direct_accounts": [{"account_id": "direct-1", "server": "https://cloud.example", "login_name": "aj"}],
          "bandwidth_limit_kbps": 512,
          "remote_poll_interval_minutes": 0,
          "connections": [
            {"id": "c1", "account_id": "direct-1", "name": "Docs", "local_path": "/home/aj/Docs", "remote_subpath": "Documents",
             "direction": "DownloadOnly", "excluded_subpaths": ["/tmp/"]},
            {"id": "c2", "account_id": "direct-1", "name": "Off", "local_path": "/x", "remote_subpath": "", "enabled": false},
            {"id": "c3", "account_id": "other", "name": "Other", "local_path": "/y", "remote_subpath": ""}
          ],
          "some_future_field": true
        }"#;
        let c: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(c.bandwidth_limit_kbps, 512);
        assert_eq!(c.remote_poll_interval_secs(), 60);
        let active: Vec<_> = c.active_connections().map(|c| c.id.as_str()).collect();
        assert_eq!(active, ["c1"]);
        assert_eq!(direction(c.connections[0].direction), Direction::DownloadOnly);
        assert!(c.connections[1].direction == SyncDirection::Bidirectional);
    }

    #[test]
    fn patterns_and_corrupt_files() {
        let custom = CustomExcludePatterns {
            added: vec![ExcludePattern { pattern: "*.iso".into(), auto_removable: false }],
            removed_defaults: vec![".git/".into()],
        };
        let eff = effective_patterns(&custom);
        assert!(eff.iter().any(|p| p.pattern == "*.iso"));
        assert!(!eff.iter().any(|p| p.pattern == ".git/"));
        assert!(eff.iter().any(|p| p.pattern == ".DS_Store" && p.auto_removable));

        let dir = std::env::temp_dir().join(format!("ripples-config-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        std::fs::write(&p, "{not json").unwrap();
        assert_eq!(AppConfig::load_from(&p), AppConfig::default());
        assert!(dir.join("config.json.corrupted").exists());
        let c = AppConfig { bandwidth_limit_kbps: 7, ..Default::default() };
        c.save_to(&p).unwrap();
        assert_eq!(AppConfig::load_from(&p).bandwidth_limit_kbps, 7);
        std::fs::write(&p, r#"{"max_file_size_bytes": 524288000}"#).unwrap();
        assert_eq!(AppConfig::load_from(&p).max_file_size_bytes, 500_000_000);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
