use crate::config::AutoTagRule;
use crate::core::model::WindowEvent;
use regex::Regex;
use std::collections::HashSet;

struct CompiledRule {
    rule: AutoTagRule,
    title_re: Option<Regex>,
}

pub struct AutoTagEngine {
    rules: Vec<CompiledRule>,
}

impl AutoTagEngine {
    pub fn new(rules: &[AutoTagRule]) -> Result<Self, String> {
        let mut compiled = Vec::with_capacity(rules.len());
        for r in rules {
            let title_re = match &r.title_regex {
                Some(pat) if !pat.is_empty() => {
                    Some(Regex::new(pat).map_err(|e| format!("rule {:?} regex error: {}", r.name, e))?)
                }
                _ => None,
            };
            compiled.push(CompiledRule {
                rule: r.clone(),
                title_re,
            });
        }
        Ok(Self { rules: compiled })
    }

    pub fn evaluate(&self, ev: &WindowEvent) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut add = |tag: String| {
            if !tag.is_empty() && seen.insert(tag.clone()) {
                out.push(tag);
            }
        };

        for cr in &self.rules {
            if !matches_rule(cr, ev) {
                continue;
            }
            if let Some(proj) = &cr.rule.project {
                if !proj.is_empty() {
                    add(format!("project:{}", proj));
                }
            }
            for t in &cr.rule.tags {
                add(t.clone());
            }
        }
        out
    }
}

fn matches_rule(cr: &CompiledRule, ev: &WindowEvent) -> bool {
    if let Some(p) = &cr.rule.process {
        if !p.is_empty() && !p.eq_ignore_ascii_case(&ev.process_name) {
            return false;
        }
    }
    if let Some(d) = &cr.rule.domain {
        if !d.is_empty() {
            match &ev.domain {
                Some(ev_d) if ev_d.eq_ignore_ascii_case(d) => {}
                _ => return false,
            }
        }
    }
    if let Some(sub) = &cr.rule.document_contains {
        if !sub.is_empty() {
            match &ev.document {
                Some(doc) if doc.to_lowercase().contains(&sub.to_lowercase()) => {}
                _ => return false,
            }
        }
    }
    if let Some(re) = &cr.title_re {
        match &ev.window_title {
            Some(t) if re.is_match(t) => {}
            _ => return false,
        }
    }
    if let Some(in_m) = cr.rule.in_meeting {
        if ev.in_meeting != in_m {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_deterministic_tags() {
        let engine = AutoTagEngine::new(&[AutoTagRule {
            name: "rust-dev".into(),
            process: Some("Code.exe".into()),
            domain: None,
            document_contains: Some("everyday-keeper".into()),
            title_regex: None,
            in_meeting: None,
            project: Some("everyday-keeper".into()),
            tags: vec!["dev".into(), "rust".into()],
        }])
        .unwrap();

        let ev = WindowEvent {
            id: "01J1".into(),
            device_id: "win-main".into(),
            start_at: 0,
            end_at: 1000,
            duration_ms: 1000,
            process_name: "code.exe".into(),
            exe_path: None,
            window_title: Some("lib.rs - Visual Studio Code".into()),
            domain: None,
            url: None,
            document: Some("mek-everyday-keeper/src/lib.rs".into()),
            is_idle: false,
            in_meeting: false,
            activity_pct: None,
            auto_tags: vec![],
            metadata: None,
        };

        let tags = engine.evaluate(&ev);
        assert_eq!(tags, vec!["project:everyday-keeper", "dev", "rust"]);
    }
}
