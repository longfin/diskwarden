//! Decide whether Mole's plan should run: LLM judgment + hard-rule guards.
//!
//! The LLM only returns a verdict and prose. It never produces paths or
//! commands that get executed, and hard rules always override it.
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::Config;
use crate::disk::Growth;
use crate::mole::Digest;
use crate::util::{gb, run_with_timeout};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Approve,
    Hold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Risk {
    pub severity: Severity,
    pub item: String,
    pub why: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Suggestion {
    pub title: String,
    #[serde(default)]
    pub est_gb: Option<f64>,
    pub how: String,
    pub why: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Judgment {
    pub verdict: Verdict,
    pub summary_ko: String,
    pub risks: Vec<Risk>,
    pub manual_suggestions: Vec<Suggestion>,
    #[serde(default)]
    pub engine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

impl Judgment {
    pub fn has_high_risk(&self) -> bool {
        self.risks.iter().any(|r| r.severity == Severity::High)
    }
}

/// What the LLM sees about the disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskInfo {
    pub free: u64,
    pub total: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub growth: Option<Growth>,
}

const PROMPT: &str = r#"너는 macOS 개발자 머신의 디스크 위생 에이전트의 '판단' 단계다.
아래 JSON은 Mole(`mo clean`)의 dry-run 결과 요약과 디스크 상태다.
`mo clean`을 승인하면 sections의 항목 전체가 영구 삭제된다(캐시는 휴지통을 거치지 않음).
review_only 항목은 Mole이 지우지 않고 사람 검토를 권하는 큰 항목이다.

해야 할 일:
1. verdict: 이 계획 전체를 실행해도 되는지 "approve" 또는 "hold".
   - 캐시/로그/빌드 산출물처럼 재생성 가능한 것만이면 approve.
   - 휴지통 비우기, 메일/메시지 등 사용자 데이터로 보이는 항목, 혹은 지금 쓰는 앱의
     캐시를 날려서 큰 비용(재다운로드 수 GB, 로그인 풀림 등)이 생기면 risks에 적고,
     high 위험이 있으면 hold.
2. summary_ko: 사용자에게 보낼 2~3문장 한국어 요약 (얼마나 확보, 무엇이 큰지, 주의점).
3. risks: 주의할 항목들.
4. manual_suggestions: review_only와 디스크 성장 추세를 보고 사람이 직접 하면 좋을 조치.
   `how`는 사람이 읽을 안내 문장이다. 이 시스템은 절대 실행하지 않는다.
   title에는 해당 review_only 항목의 영문 이름(예: "Docker storage")을 포함하라.
   est_gb는 쓰지 마라(시스템이 Mole 수치로 채운다).
경로나 숫자를 새로 만들어내지 말고 입력에 있는 정보만 근거로 써라.
짧게 써라: risks는 중요한 순으로 최대 4개, manual_suggestions는 최대 3개,
각 why와 how는 한 문장. (응답 길이가 곧 스캔 대기 시간이다.)

입력:
"#;

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "verdict": {"type": "string", "enum": ["approve", "hold"]},
            "summary_ko": {"type": "string"},
            "risks": {"type": "array", "items": {
                "type": "object",
                "properties": {
                    "severity": {"type": "string", "enum": ["low", "medium", "high"]},
                    "item": {"type": "string"},
                    "why": {"type": "string"}
                },
                "required": ["severity", "item", "why"]
            }},
            "manual_suggestions": {"type": "array", "items": {
                "type": "object",
                "properties": {
                    "title": {"type": "string"},
                    "est_gb": {"type": "number"},
                    "how": {"type": "string"},
                    "why": {"type": "string"}
                },
                "required": ["title", "how", "why"]
            }}
        },
        "required": ["verdict", "summary_ko", "risks", "manual_suggestions"]
    })
}

/// review-only keyword -> (how, why). Shown to the user, never executed.
const KNOWN_REVIEW: &[(&str, &str, &str)] = &[
    (
        "docker",
        "`docker system df -v`로 확인 후 `docker system prune` (볼륨은 신중히)",
        "사용 안 하는 이미지/볼륨/빌드 캐시",
    ),
    (
        "hugging face",
        "`huggingface-cli scan-cache` 후 `delete-cache`로 안 쓰는 모델 제거",
        "모델 가중치는 재다운로드 비용이 큼",
    ),
    (
        "lima",
        "`limactl list`로 안 쓰는 VM 확인 후 `limactl delete`",
        "VM 디스크 이미지",
    ),
    (
        "build artifacts",
        "`mo purge --dry-run`으로 오래된 프로젝트 산출물 검토",
        "node_modules/dist/.venv 등",
    ),
    (
        "mail",
        "메일 앱에서 첨부파일/오래된 메일함 정리",
        "사용자 데이터 - 자동 정리 대상 아님",
    ),
];

/// Plan entries that always block unattended execution: (prefix, why).
const HARD_RISKS: &[(&str, &str)] = &[("trash", "휴지통 비우기는 되돌릴 수 없음")];

pub fn rules(d: &Digest) -> Judgment {
    let mut risks = vec![];
    for e in d.sections.iter().flat_map(|s| &s.entries) {
        let lower = e.what.to_lowercase();
        for (prefix, why) in HARD_RISKS {
            if lower.starts_with(prefix) {
                risks.push(Risk {
                    severity: Severity::High,
                    item: e.what.clone(),
                    why: (*why).into(),
                });
            }
        }
    }
    let manual_suggestions = d
        .review_only
        .iter()
        .filter_map(|r| {
            let lower = r.what.to_lowercase();
            KNOWN_REVIEW
                .iter()
                .find(|(k, _, _)| lower.contains(k))
                .map(|(_, how, why)| Suggestion {
                    title: r.what.chars().take(80).collect(),
                    est_gb: Some((r.bytes / 1e7).round() / 100.0),
                    how: (*how).into(),
                    why: (*why).into(),
                })
        })
        .collect();
    let verdict = if risks.iter().any(|r| r.severity == Severity::High) {
        Verdict::Hold
    } else {
        Verdict::Approve
    };
    Judgment {
        verdict,
        summary_ko: format!(
            "Mole 계획으로 약 {} 확보 가능 ({}개 항목). 규칙 기반 판단(LLM 미사용).",
            gb(d.potential_bytes),
            d.potential_items
        ),
        risks,
        manual_suggestions,
        engine: "rules".into(),
        cost_usd: None,
    }
}

/// Run the judge as a bare model call. Without these, `claude -p` loads the
/// person's whole setup (MCP servers, plugins, skills, CLAUDE.md) into every
/// judgment: measured at ~500k input tokens and ~15s extra per scan.
const LEAN: &[&str] = &[
    "--safe-mode",
    "--strict-mcp-config",
    "--system-prompt",
    // Without this the model sometimes drafts the answer as prose first and
    // then submits it, paying for the output twice.
    "You are the judgment step of a disk-hygiene agent. Do not write any prose, draft or \
     explanation: your first and only action is to submit the structured output, exactly once.",
];

/// Ask Claude Code headless (`claude -p`, no tools) for a structured judgment.
/// `Err` carries a human-readable reason; callers fall back to [`rules`].
pub fn llm(d: &Digest, disk: &DiskInfo, cfg: &Config, cwd: &Path) -> Result<Judgment, String> {
    if !cfg.llm.enabled {
        return Err("llm disabled".into());
    }
    let claude = which::which("claude")
        .ok()
        .or_else(|| {
            dirs::home_dir()
                .map(|h| h.join(".local/bin/claude"))
                .filter(|p| p.is_file())
        })
        .ok_or("claude CLI not found")?;
    let payload = json!({"disk": disk, "mole_plan": d});
    let run = |lean: bool| {
        let mut cmd = Command::new(&claude);
        cmd.current_dir(cwd).args([
            "-p",
            &format!("{PROMPT}{payload}"),
            "--tools",
            "", // judgment only: no file/shell access
            "--output-format",
            "json",
            "--json-schema",
            &schema().to_string(),
            "--no-session-persistence",
            "--model",
            &cfg.llm.model,
        ]);
        if lean {
            cmd.args(LEAN);
        }
        run_with_timeout(cmd, Duration::from_secs(cfg.llm.timeout_seconds))
            .map_err(|e| e.to_string())
    };
    let mut out = run(true)?;
    // A Claude Code too old for the lean flags rejects them outright.
    if !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("unknown option") {
        out = run(false)?;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut j = parse_llm_output(&stdout)
        .ok_or_else(|| format!("unusable llm output: {}", head(&stdout)))?;
    j.engine = format!("llm:{}", cfg.llm.model);
    Ok(j)
}

/// Accepts Claude Code's `--output-format json` envelope: prefers
/// `structured_output`, falls back to a JSON object embedded in `result`.
pub fn parse_llm_output(stdout: &str) -> Option<Judgment> {
    let env: Value = serde_json::from_str(stdout).ok()?;
    let body = match env.get("structured_output") {
        Some(v) if v.is_object() => v.clone(),
        _ => {
            let text = env.get("result")?.as_str()?;
            let (a, b) = (text.find('{')?, text.rfind('}')?);
            serde_json::from_str(&text[a..=b]).ok()?
        }
    };
    let mut j: Judgment = serde_json::from_value(body).ok()?;
    j.cost_usd = env.get("total_cost_usd").and_then(Value::as_f64);
    Some(j)
}

fn head(s: &str) -> String {
    s.chars().take(300).collect()
}

/// Sizes always come from Mole, never from the LLM: match each suggestion to
/// the review-only item whose name words it mentions most (ties → larger item)
/// and take that item's size; unmatched suggestions get no size at all.
pub fn ground_sizes(j: &mut Judgment, d: &Digest) {
    for s in &mut j.manual_suggestions {
        s.est_gb = review_item(&s.title, d).map(|i| (d.review_only[i].bytes / 1e7).round() / 100.0);
    }
}

/// Words too common in item names to say which item a title means.
const GENERIC: &[&str] = &[
    "cache",
    "caches",
    "data",
    "storage",
    "files",
    "file",
    "unused",
    "old",
    "logs",
    "large",
    "app",
    "apps",
    "user",
    "system",
    "temp",
    "downloads",
];

/// The review-only item (index into `d.review_only`) a suggestion is about:
/// the one whose name words its title mentions most (ties → larger item).
/// At least one of those words must be distinctive: "cache 증가 추세" is not
/// about "Hugging Face cache", but "Docker 이미지 정리" is about Docker.
/// Sizes and the page's buttons hang off this, never off the LLM's text.
pub fn review_item(title: &str, d: &Digest) -> Option<usize> {
    let title = title.to_lowercase();
    d.review_only
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let name = r.what.split('·').next().unwrap_or(&r.what).to_lowercase();
            let words: Vec<_> = name.split_whitespace().filter(|w| w.len() >= 3).collect();
            let hits: Vec<_> = words.iter().filter(|w| title.contains(**w)).collect();
            // A name made only of generic words ("Large files") counts in full.
            let enough = hits.iter().any(|w| !GENERIC.contains(w))
                || (!hits.is_empty() && hits.len() == words.len());
            enough.then_some((hits.len(), r.bytes, i))
        })
        .max_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)))
        .map(|(_, _, i)| i)
}

/// Hard rules win: rule risks are merged at their own severity (replacing the
/// LLM's take on the same item), and a rule-level hold can't become approve.
pub fn apply_guards(llm: Option<Judgment>, rules: Judgment) -> Judgment {
    let Some(mut j) = llm else { return rules };
    for rr in rules.risks.iter().rev() {
        let key = rr
            .item
            .split('·')
            .next()
            .unwrap_or(&rr.item)
            .trim()
            .to_lowercase();
        j.risks.retain(|r| !r.item.to_lowercase().contains(&key));
        j.risks.insert(
            0,
            Risk {
                why: format!("{} (hard rule)", rr.why),
                ..rr.clone()
            },
        );
    }
    if rules.verdict == Verdict::Hold && j.verdict != Verdict::Hold {
        j.verdict = Verdict::Hold;
        j.engine.push_str("+guard");
    }
    j
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mole::parse_dry_run;

    fn digest() -> Digest {
        parse_dry_run(include_str!("../tests/fixtures/dry_run_macos.txt")).unwrap()
    }

    #[test]
    fn rules_hold_on_trash_and_suggest_review_items() {
        let r = rules(&digest());
        assert_eq!(r.verdict, Verdict::Hold);
        assert_eq!(r.risks[0].severity, Severity::High);
        let titles: String = r
            .manual_suggestions
            .iter()
            .map(|s| s.title.to_lowercase())
            .collect();
        assert!(titles.contains("docker") && titles.contains("hugging face"));
    }

    #[test]
    fn llm_cannot_override_hard_rule() {
        let llm = Judgment {
            verdict: Verdict::Approve,
            summary_ko: "ok".into(),
            risks: vec![Risk {
                severity: Severity::Medium,
                item: "Trash · would empty".into(),
                why: "x".into(),
            }],
            manual_suggestions: vec![],
            engine: "llm:test".into(),
            cost_usd: None,
        };
        let j = apply_guards(Some(llm), rules(&digest()));
        assert_eq!(j.verdict, Verdict::Hold);
        assert_eq!(j.engine, "llm:test+guard");
        let trash: Vec<_> = j
            .risks
            .iter()
            .filter(|r| r.item.to_lowercase().contains("trash"))
            .collect();
        assert_eq!(trash.len(), 1);
        assert_eq!(trash[0].severity, Severity::High);
    }

    #[test]
    fn sizes_come_from_mole_not_llm() {
        let sugg = |t: &str| Suggestion {
            title: t.into(),
            est_gb: Some(99.0),
            how: String::new(),
            why: String::new(),
        };
        let mut j = rules(&digest());
        j.manual_suggestions = vec![
            sugg("Hugging Face 캐시 모델 정리"),
            sugg("Docker storage 정리"),
            sugg("휴지통 직접 검토"),
            sugg("cache 증가 추세 확인"), // one generic word: not Hugging Face cache
            sugg("Docker 이미지/볼륨 정리"), // brand alone: the larger Docker item
        ];
        ground_sizes(&mut j, &digest());
        let est: Vec<_> = j.manual_suggestions.iter().map(|s| s.est_gb).collect();
        assert_eq!(est, vec![Some(3.92), Some(24.19), None, None, Some(24.19)]);
    }

    #[test]
    fn missing_llm_falls_back_to_rules() {
        assert_eq!(apply_guards(None, rules(&digest())).engine, "rules");
    }

    #[test]
    fn parses_claude_envelopes() {
        let structured = r#"{"type":"result","total_cost_usd":0.01,"structured_output":
            {"verdict":"approve","summary_ko":"s","risks":[],"manual_suggestions":[]}}"#;
        let j = parse_llm_output(structured).unwrap();
        assert_eq!(j.verdict, Verdict::Approve);
        assert_eq!(j.cost_usd, Some(0.01));
        let in_text = r#"{"result":"here: {\"verdict\":\"hold\",\"summary_ko\":\"s\",\"risks\":[],\"manual_suggestions\":[]}"}"#;
        assert_eq!(parse_llm_output(in_text).unwrap().verdict, Verdict::Hold);
        assert!(parse_llm_output(r#"{"result":"no json here"}"#).is_none());
        assert!(
            parse_llm_output(r#"{"structured_output":{"verdict":"delete-everything"}}"#).is_none()
        );
    }
}
