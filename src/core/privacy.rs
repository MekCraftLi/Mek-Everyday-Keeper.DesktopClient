use crate::config::PrivacyConfig;
use crate::core::model::WindowEvent;
use regex::Regex;

pub struct PrivacyFilter {
    redact_processes: Vec<String>,
    redact_title_regexes: Vec<Regex>,
    skip_screenshot_processes: Vec<String>,
}

impl PrivacyFilter {
    pub fn new(cfg: &PrivacyConfig) -> Result<Self, String> {
        let mut regexes = Vec::with_capacity(cfg.redact_title_patterns.len());
        for pat in &cfg.redact_title_patterns {
            let re = Regex::new(pat).map_err(|e| format!("invalid privacy regex {:?}: {}", pat, e))?;
            regexes.push(re);
        }
        Ok(Self {
            redact_processes: cfg.redact_processes.iter().map(|s| s.to_lowercase()).collect(),
            redact_title_regexes: regexes,
            skip_screenshot_processes: cfg.skip_screenshot_processes.iter().map(|s| s.to_lowercase()).collect(),
        })
    }

    /// Applies redaction rules in place while preserving duration statistics.
    pub fn apply(&self, ev: &mut WindowEvent) -> bool {
        let proc_lower = ev.process_name.to_lowercase();
        let mut matched = self.redact_processes.iter().any(|p| p == &proc_lower);

        if !matched {
            if let Some(title) = &ev.window_title {
                if self.redact_title_regexes.iter().any(|re| re.is_match(title)) {
                    matched = true;
                }
            }
        }
        if !matched {
            if let Some(url) = &ev.url {
                if self.redact_title_regexes.iter().any(|re| re.is_match(url)) {
                    matched = true;
                }
            }
        }

        if matched {
            ev.window_title = Some("[REDACTED]".to_string());
            if ev.url.is_some() {
                ev.url = Some("[REDACTED]".to_string());
            }
            if ev.document.is_some() {
                ev.document = Some("[REDACTED]".to_string());
            }
        }
        matched
    }

    pub fn should_skip_screenshot(&self, process_name: &str, window_title: Option<&str>) -> bool {
        let proc_lower = process_name.to_lowercase();
        if self.skip_screenshot_processes.iter().any(|p| p == &proc_lower) {
            return true;
        }
        if let Some(title) = window_title {
            if self.redact_title_regexes.iter().any(|re| re.is_match(title)) {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::model::WindowEvent;

    #[test]
    fn redacts_sensitive_process_and_title() {
        let cfg = PrivacyConfig {
            redact_processes: vec!["KeePassXC.exe".to_string()],
            redact_title_patterns: vec!["(?i)incognito".to_string()],
            skip_screenshot_processes: vec!["KeePassXC.exe".to_string()],
        };
        let filter = PrivacyFilter::new(&cfg).unwrap();

        let mut ev = WindowEvent {
            id: "01J1".into(),
            device_id: "win-main".into(),
            start_at: 1000,
            end_at: 5000,
            duration_ms: 4000,
            process_name: "chrome.exe".into(),
            exe_path: None,
            window_title: Some("Bank Login - Incognito".into()),
            domain: Some("bank.example".into()),
            url: Some("https://bank.example/secret".into()),
            document: None,
            is_idle: false,
            in_meeting: false,
            activity_pct: None,
            auto_tags: vec![],
            metadata: None,
        };
        assert!(filter.apply(&mut ev));
        assert_eq!(ev.window_title.as_deref(), Some("[REDACTED]"));
        assert_eq!(ev.url.as_deref(), Some("[REDACTED]"));
        assert!(filter.should_skip_screenshot("keepassxc.exe", None));
        assert!(filter.should_skip_screenshot("chrome.exe", Some("InCoGnItO")));
        assert!(!filter.should_skip_screenshot("Code.exe", Some("main.rs")));
    }
}
