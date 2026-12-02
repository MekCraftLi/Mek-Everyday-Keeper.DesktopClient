use crate::core::model::ForegroundSnapshot;
use regex::Regex;
use std::sync::OnceLock;

/// Enriches a raw ForegroundSnapshot with structured `domain`, `url`, and `document`
/// extracted from common browsers, IDEs, editors, and office suites (ManicTime-style context).
pub fn enrich_context(snap: &mut ForegroundSnapshot) {
    let proc = snap.process_name.to_lowercase();
    let title = match &snap.window_title {
        Some(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => return,
    };

    // 1. Browsers: extract URL/domain if present in title, or clean page title as document.
    if is_browser(&proc) {
        if snap.domain.is_none() {
            if let Some(url) = &snap.url {
                snap.domain = extract_domain_from_url(url);
            } else if let Some(dom) = extract_domain_from_text(&title) {
                snap.domain = Some(dom);
            }
        }
        if snap.document.is_none() {
            snap.document = Some(strip_browser_suffix(&title));
        }
        return;
    }

    // 2. VS Code / Cursor / Windsurf: "file.rs - workspace - Visual Studio Code"
    if proc == "code.exe" || proc == "cursor.exe" || proc == "windsurf.exe" {
        let parts: Vec<&str> = title.split(" - ").map(str::trim).collect();
        if parts.len() >= 3 {
            let file = parts[0].trim_start_matches('●').trim();
            let workspace = parts[1];
            snap.document = Some(format!("{}/{}", workspace, file));
        } else if parts.len() == 2 {
            snap.document = Some(parts[0].trim_start_matches('●').trim().to_string());
        }
        return;
    }

    // 3. JetBrains IDEs (idea64.exe, goland64.exe, rustrover64.exe, clion64.exe, pycharm64.exe)
    // Title pattern: "project – file.go" or "project - file.rs"
    if is_jetbrains(&proc) {
        let normalized = title.replace(" – ", " - ");
        let parts: Vec<&str> = normalized.split(" - ").map(str::trim).collect();
        if parts.len() >= 2 {
            snap.document = Some(format!("{}/{}", parts[0], parts[1]));
        } else {
            snap.document = Some(title);
        }
        return;
    }

    // 4. Office & PDF readers: "Document.docx - Word", "Sheet.xlsx - Excel", "Spec.pdf - Adobe Acrobat"
    if matches!(
        proc.as_str(),
        "winword.exe"
            | "excel.exe"
            | "powerpnt.exe"
            | "wps.exe"
            | "et.exe"
            | "wpp.exe"
            | "acrobat.exe"
            | "acrord32.exe"
            | "sumatrapdf.exe"
            | "obsidian.exe"
    ) {
        if let Some((left, _)) = title.rsplit_once(" - ") {
            snap.document = Some(left.trim().to_string());
        } else {
            snap.document = Some(title);
        }
    }
}

fn is_browser(proc: &str) -> bool {
    matches!(
        proc,
        "chrome.exe"
            | "msedge.exe"
            | "firefox.exe"
            | "brave.exe"
            | "opera.exe"
            | "vivaldi.exe"
            | "arc.exe"
            | "chrome"
            | "firefox"
    )
}

fn is_jetbrains(proc: &str) -> bool {
    matches!(
        proc,
        "idea64.exe"
            | "goland64.exe"
            | "rustrover64.exe"
            | "pycharm64.exe"
            | "clion64.exe"
            | "webstorm64.exe"
            | "rider64.exe"
    )
}

fn strip_browser_suffix(title: &str) -> String {
    for suffix in [
        " - Google Chrome",
        " - Microsoft​ Edge",
        " - Microsoft Edge",
        " — Mozilla Firefox",
        " - Mozilla Firefox",
        " - Brave",
    ] {
        if let Some(stripped) = title.strip_suffix(suffix) {
            return stripped.trim().to_string();
        }
    }
    title.to_string()
}

pub fn extract_domain_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let host_port = without_scheme.split('/').next()?;
    let host = host_port.split(':').next()?.trim().to_lowercase();
    if host.is_empty() || !host.contains('.') {
        return None;
    }
    Some(host)
}

fn extract_domain_from_text(text: &str) -> Option<String> {
    static DOMAIN_RE: OnceLock<Regex> = OnceLock::new();
    let re = DOMAIN_RE.get_or_init(|| {
        Regex::new(r"(?i)\b([a-z0-9](?:[a-z0-9\-]{0,61}[a-z0-9])?\.(?:com|org|net|io|dev|rs|cn|app|ai|edu|gov|co|me|tv|gg))\b")
            .unwrap()
    });
    if let Some(cap) = re.captures(text) {
        return Some(cap[1].to_lowercase());
    }
    // Well-known site title heuristics when URL bar isn't read via UIA
    let lower = text.to_lowercase();
    if lower.contains("github") {
        return Some("github.com".to_string());
    }
    if lower.contains("stack overflow") {
        return Some("stackoverflow.com".to_string());
    }
    if lower.contains("bilibili") || text.contains("哔哩哔哩") {
        return Some("bilibili.com".to_string());
    }
    if lower.contains("youtube") {
        return Some("youtube.com".to_string());
    }
    if lower.contains("zhihu") || text.contains("知乎") {
        return Some("zhihu.com".to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enriches_vscode_jetbrains_browser_and_office() {
        let mut s1 = ForegroundSnapshot {
            process_name: "Code.exe".into(),
            exe_path: None,
            window_title: Some("● worker.rs - mek-everyday-keeper - Visual Studio Code".into()),
            domain: None,
            url: None,
            document: None,
        };
        enrich_context(&mut s1);
        assert_eq!(s1.document.as_deref(), Some("mek-everyday-keeper/worker.rs"));

        let mut s2 = ForegroundSnapshot {
            process_name: "chrome.exe".into(),
            exe_path: None,
            window_title: Some("MekCraftLi/Mek-Everyday-Keeper · GitHub - Google Chrome".into()),
            domain: None,
            url: None,
            document: None,
        };
        enrich_context(&mut s2);
        assert_eq!(s2.domain.as_deref(), Some("github.com"));
        assert_eq!(
            s2.document.as_deref(),
            Some("MekCraftLi/Mek-Everyday-Keeper · GitHub")
        );

        let mut s3 = ForegroundSnapshot {
            process_name: "WINWORD.EXE".into(),
            exe_path: None,
            window_title: Some("Architecture Spec.docx - Word".into()),
            domain: None,
            url: None,
            document: None,
        };
        enrich_context(&mut s3);
        assert_eq!(s3.document.as_deref(), Some("Architecture Spec.docx"));
    }
}
