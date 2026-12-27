use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use stock_analyst_backend::config::AppConfig;
use stock_analyst_backend::dcf::{self, DcfInput, DcfOutput};
use stock_analyst_backend::services::fmp::{StockFinancials, StockNewsItem};
use stock_analyst_backend::services::llm::{
    sanitize_json_response, LlmClient, LlmDcfParams, RawDcfOutput,
};

const DEFAULT_SUITE: &str = "dcf";
const DEFAULT_GOLDEN_PATH: &str = "evals/golden/dcf_v1.jsonl";
const DEFAULT_RUBRIC_PATH: &str = "evals/rubrics/dcf_judge_v1.md";
const DEFAULT_OUT_DIR: &str = "evals/results";
const DEFAULT_JUDGE_MODEL: &str = "gemini-4-carbon";
const FALLBACK_REPORT_SIGNATURE: &str = "【Yahoo Finance 実財務＆CAPM自走算出レポート】";

const HARD_RANGE_DEVIATION_PP: f64 = 5.0;
const GATE_MIN_RANGE_FIT_RATE: f64 = 0.80;
const GATE_MIN_AXIS_AVG: f64 = 3.5;
const GATE_MIN_FINANCIAL_CONSISTENCY: u8 = 3;

const EPSILON: f64 = 1e-9;

#[derive(Debug, Clone)]
struct CliArgs {
    suite: String,
    golden_path: PathBuf,
    rubric_path: PathBuf,
    out_dir: PathBuf,
    runs: usize,
    judge_model: String,
    sut_model: Option<String>,
    mock: bool,
    show_help: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct GoldenDcfCase {
    id: String,
    category: String,
    as_of_date: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    reviewer: Option<String>,
    #[serde(default)]
    reviewed_at: Option<String>,
    #[serde(default)]
    notes: Option<String>,
    financials: StockFinancials,
    news: Vec<StockNewsItem>,
    expected: ExpectedDcf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExpectedDcf {
    growth_rate_base_range: [f64; 2],
    growth_rate_bull_range: [f64; 2],
    growth_rate_bear_range: [f64; 2],
    #[serde(default = "default_min_spread")]
    min_spread: f64,
    #[serde(default)]
    required_reasoning_points: Vec<String>,
    #[serde(default)]
    forbidden_claims: Vec<String>,
}

fn default_min_spread() -> f64 {
    0.01
}

#[derive(Debug, Clone)]
struct LoadedRubric {
    version: String,
    sha256_full: String,
    sha256_short: String,
    system_prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CheckSeverity {
    Hard,
    Soft,
    Info,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CheckResult {
    id: String,
    name: String,
    passed: bool,
    hard: bool,
    severity: CheckSeverity,
    message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RangeDeviations {
    base_in_range: bool,
    bull_in_range: bool,
    bear_in_range: bool,
    base_deviation_pp: f64,
    bull_deviation_pp: f64,
    bear_deviation_pp: f64,
    max_deviation_pp: f64,
    fitted_scenarios: usize,
    total_scenarios: usize,
}

#[derive(Debug, Clone)]
struct DeterministicEval {
    checks: Vec<CheckResult>,
    hard_pass: bool,
    soft_warnings: usize,
    range_deviations: RangeDeviations,
    dcf_output: Option<DcfOutput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JudgeAxisScore {
    score: u8,
    reason_ja: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JudgeResponse {
    growth_plausibility: JudgeAxisScore,
    financial_consistency: JudgeAxisScore,
    reasoning_quality: JudgeAxisScore,
    #[serde(default)]
    critical_flags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MeasuredGrowthRates {
    base: f64,
    bull: f64,
    bear: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CaseReport {
    id: String,
    category: String,
    ticker: String,
    as_of_date: String,
    draft: bool,
    reviewer: Option<String>,
    reviewed_at: Option<String>,
    notes: Option<String>,
    mock: bool,
    measured_growth_rates: Option<MeasuredGrowthRates>,
    expected: ExpectedDcf,
    auto_wacc: Option<f64>,
    auto_terminal_growth: Option<f64>,
    implied_growth_rate: Option<f64>,
    dcf_output: Option<DcfOutput>,
    reasoning_ja: Option<String>,
    deterministic_checks: Vec<CheckResult>,
    det_hard_pass: bool,
    det_soft_warnings: usize,
    range_deviations: Option<RangeDeviations>,
    judge_status: String,
    judge_skip_reason: Option<String>,
    judge: Option<JudgeResponse>,
    infra_error: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AxisAggregate {
    avg: Option<f64>,
    min: Option<u8>,
    max: Option<u8>,
    low_score_count: usize,
    evaluated_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SuiteAggregates {
    total_cases: usize,
    hard_pass_cases: usize,
    hard_failure_cases: usize,
    hard_pass_rate: f64,
    total_soft_warnings: usize,
    fitted_scenarios: usize,
    total_scenarios: usize,
    range_fit_rate: f64,
    case_all_in_range_count: usize,
    case_range_fit_rate: f64,
    max_range_deviation_pp: f64,
    judged_cases: usize,
    judge_skipped_cases: usize,
    judge_infra_error_cases: usize,
    sut_infra_error_cases: usize,
    growth_plausibility: AxisAggregate,
    financial_consistency: AxisAggregate,
    reasoning_quality: AxisAggregate,
    overall_judge_avg: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GateVerdict {
    status: String,
    passed: bool,
    reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReportMeta {
    suite: String,
    sut_model: String,
    sut_model_resolved: String,
    judge_model: String,
    rubric_path: String,
    rubric_version: String,
    rubric_sha256_short: String,
    rubric_sha256: String,
    golden_path: String,
    golden_case_count: usize,
    runs_per_case: usize,
    timestamp_utc: String,
    mock: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EvalReport {
    meta: ReportMeta,
    aggregates: SuiteAggregates,
    gate: GateVerdict,
    cases: Vec<CaseReport>,
}

fn print_usage() {
    println!(
        "Usage: eval_runner [OPTIONS]\n\
         Run from repository root.\n\n\
         Options:\n\
           --suite <name>         Suite name (MVP supports only: dcf) [default: dcf]\n\
           --golden <path>        Path to golden JSONL [default: evals/golden/dcf_v1.jsonl]\n\
           --rubric <path>        Path to judge rubric markdown [default: evals/rubrics/dcf_judge_v1.md]\n\
           --out <dir>            Output directory for reports [default: evals/results]\n\
           --runs <n>             Runs per case (MVP executes N=1) [default: 1]\n\
           --judge-model <id>     Judge model ID [default: $EVAL_JUDGE_MODEL or gemini-4-carbon]\n\
           --sut-model <id>       Override SUT model ID (default from LLM_MODEL / config)\n\
           --mock                 Force mock smoke mode (no network / no API key)\n\
           -h, --help             Show this help"
    );
}

fn parse_cli_args<I>(iter: I) -> Result<CliArgs>
where
    I: IntoIterator<Item = String>,
{
    let default_judge = env::var("EVAL_JUDGE_MODEL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_JUDGE_MODEL.to_string());

    let mut args = CliArgs {
        suite: DEFAULT_SUITE.to_string(),
        golden_path: PathBuf::from(DEFAULT_GOLDEN_PATH),
        rubric_path: PathBuf::from(DEFAULT_RUBRIC_PATH),
        out_dir: PathBuf::from(DEFAULT_OUT_DIR),
        runs: 1,
        judge_model: default_judge,
        sut_model: None,
        mock: false,
        show_help: false,
    };

    let mut it = iter.into_iter();
    let _bin = it.next();

    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                args.show_help = true;
                return Ok(args);
            }
            "--mock" => {
                args.mock = true;
            }
            "--suite" => {
                let val = it.next().context("Missing value for --suite")?;
                args.suite = val;
            }
            "--golden" => {
                let val = it.next().context("Missing value for --golden")?;
                args.golden_path = PathBuf::from(val);
            }
            "--rubric" => {
                let val = it.next().context("Missing value for --rubric")?;
                args.rubric_path = PathBuf::from(val);
            }
            "--out" => {
                let val = it.next().context("Missing value for --out")?;
                args.out_dir = PathBuf::from(val);
            }
            "--runs" => {
                let val = it.next().context("Missing value for --runs")?;
                let parsed: usize = val
                    .parse()
                    .with_context(|| format!("Invalid integer for --runs: {}", val))?;
                if parsed == 0 {
                    bail!("--runs must be >= 1");
                }
                args.runs = parsed;
            }
            "--judge-model" => {
                let val = it.next().context("Missing value for --judge-model")?;
                if val.trim().is_empty() {
                    bail!("--judge-model cannot be empty");
                }
                args.judge_model = val.trim().to_string();
            }
            "--sut-model" => {
                let val = it.next().context("Missing value for --sut-model")?;
                if val.trim().is_empty() {
                    bail!("--sut-model cannot be empty");
                }
                args.sut_model = Some(val.trim().to_string());
            }
            other => {
                bail!("Unknown CLI argument: {}", other);
            }
        }
    }

    if args.suite != "dcf" {
        bail!(
            "Unsupported --suite '{}'. Only 'dcf' is supported in MVP.",
            args.suite
        );
    }

    Ok(args)
}

fn sanitize_base_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(start) = trimmed.find("](") {
        if let Some(end) = trimmed[start + 2..].find(')') {
            return trimmed[start + 2..start + 2 + end]
                .trim_end_matches('/')
                .to_string();
        }
    }
    trimmed.trim_end_matches('/').to_string()
}

fn build_eval_config(args: &CliArgs) -> AppConfig {
    let mut cfg = AppConfig::from_env();

    if let Ok(eval_key) = env::var("EVAL_LLM_API_KEY") {
        let trimmed = eval_key.trim();
        if !trimmed.is_empty() {
            cfg.llm_api_key = trimmed.to_string();
        }
    }

    if let Ok(eval_base) = env::var("EVAL_LLM_API_BASE_URL") {
        let trimmed = eval_base.trim();
        if !trimmed.is_empty() {
            cfg.llm_api_base_url = sanitize_base_url(trimmed);
        }
    }

    if let Some(sut_model) = &args.sut_model {
        cfg.llm_model = sut_model.clone();
    }

    cfg
}

fn resolve_sut_model_display(cfg: &AppConfig) -> String {
    if cfg
        .llm_api_base_url
        .contains("generativelanguage.googleapis.com")
        && cfg.llm_model.eq_ignore_ascii_case("neon")
    {
        "gemini-4-neon".to_string()
    } else {
        cfg.llm_model.clone()
    }
}

fn load_golden_cases(path: &Path) -> Result<Vec<GoldenDcfCase>> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("Failed to read golden JSONL at {}", path.display()))?;

    let mut cases = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let case: GoldenDcfCase = serde_json::from_str(trimmed).with_context(|| {
            format!(
                "Failed to parse golden JSONL line {} in {}",
                idx + 1,
                path.display()
            )
        })?;
        cases.push(case);
    }

    if cases.is_empty() {
        bail!("Golden JSONL {} contains no cases", path.display());
    }

    Ok(cases)
}

fn load_rubric(path: &Path) -> Result<LoadedRubric> {
    let raw_bytes = fs::read(path)
        .with_context(|| format!("Failed to read rubric file at {}", path.display()))?;
    let sha256_full = sha256_hex(&raw_bytes);
    let sha256_short: String = sha256_full.chars().take(12).collect();

    let text = String::from_utf8(raw_bytes)
        .with_context(|| format!("Rubric file {} is not valid UTF-8", path.display()))?;
    let (version, body) = parse_rubric_front_matter(&text);

    if body.trim().is_empty() {
        bail!("Rubric file {} has an empty prompt body", path.display());
    }

    Ok(LoadedRubric {
        version,
        sha256_full,
        sha256_short,
        system_prompt: body,
    })
}

fn parse_rubric_front_matter(text: &str) -> (String, String) {
    let mut version = "unknown".to_string();
    let trimmed = text.trim_start();
    if let Some(after_open) = trimmed.strip_prefix("---") {
        let after_newline = after_open
            .strip_prefix("\r\n")
            .or_else(|| after_open.strip_prefix('\n'))
            .unwrap_or(after_open);
        let mut lines = after_newline.lines();
        let mut body_lines = Vec::new();
        let mut in_front_matter = true;

        for line in &mut lines {
            if in_front_matter {
                if line.trim() == "---" {
                    in_front_matter = false;
                    continue;
                }
                if let Some(rest) = line.trim().strip_prefix("rubric_version:") {
                    let v = rest.trim().trim_matches('"').trim_matches('\'');
                    if !v.is_empty() {
                        version = v.to_string();
                    }
                }
            } else {
                body_lines.push(line);
            }
        }

        if !in_front_matter {
            return (version, body_lines.join("\n").trim().to_string());
        }
    }

    (version, text.trim().to_string())
}

// Self-contained FIPS 180-4 SHA-256 implementation (no external crate required).
const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn sha256_digest(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0x00);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().enumerate().take(16) {
            let offset = i * 4;
            *word = u32::from_be_bytes([
                chunk[offset],
                chunk[offset + 1],
                chunk[offset + 2],
                chunk[offset + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        let mut f = h[5];
        let mut g = h[6];
        let mut hh = h[7];

        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        let bytes = word.to_be_bytes();
        let offset = i * 4;
        out[offset] = bytes[0];
        out[offset + 1] = bytes[1];
        out[offset + 2] = bytes[2];
        out[offset + 3] = bytes[3];
    }
    out
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = sha256_digest(data);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{:02x}", byte));
    }
    hex
}

fn contains_japanese(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch as u32,
            0x3040..=0x309F | // Hiragana
            0x30A0..=0x30FF | // Katakana
            0x4E00..=0x9FFF   // CJK Unified Ideographs
        )
    })
}

fn range_deviation_pp(value: f64, range: [f64; 2]) -> f64 {
    if !value.is_finite() {
        return f64::INFINITY;
    }
    let min_v = range[0].min(range[1]);
    let max_v = range[0].max(range[1]);
    if value < min_v {
        (min_v - value) * 100.0
    } else if value > max_v {
        (value - max_v) * 100.0
    } else {
        0.0
    }
}

fn round_two(v: f64) -> f64 {
    if v.is_finite() {
        (v * 100.0).round() / 100.0
    } else {
        v
    }
}

/// Pure deterministic evaluation of D1–D8 over `(expected, financials, raw_output, is_mock)`.
fn evaluate_deterministic_checks(
    expected: &ExpectedDcf,
    financials: &StockFinancials,
    raw_output: &RawDcfOutput,
    is_mock: bool,
) -> DeterministicEval {
    let mut checks = Vec::new();
    let p = &raw_output.parsed;

    // D1: Non-fallback check (Hard)
    let d1 = if is_mock {
        CheckResult {
            id: "D1".to_string(),
            name: "non_fallback".to_string(),
            passed: false,
            hard: true,
            severity: CheckSeverity::Hard,
            message: "mock mode".to_string(),
        }
    } else if raw_output.raw_response.trim().is_empty() {
        CheckResult {
            id: "D1".to_string(),
            name: "non_fallback".to_string(),
            passed: false,
            hard: true,
            severity: CheckSeverity::Hard,
            message: "empty raw LLM response".to_string(),
        }
    } else if p.reasoning_ja.contains(FALLBACK_REPORT_SIGNATURE) {
        CheckResult {
            id: "D1".to_string(),
            name: "non_fallback".to_string(),
            passed: false,
            hard: true,
            severity: CheckSeverity::Hard,
            message: "fallback contamination detected in reasoning_ja".to_string(),
        }
    } else {
        CheckResult {
            id: "D1".to_string(),
            name: "non_fallback".to_string(),
            passed: true,
            hard: true,
            severity: CheckSeverity::Hard,
            message: "raw LLM response obtained without fallback".to_string(),
        }
    };
    checks.push(d1);

    // D2: JSON parse & schema + finite numbers (Hard)
    let cleaned = sanitize_json_response(&raw_output.raw_response);
    let reparse_ok = serde_json::from_str::<LlmDcfParams>(&cleaned);
    let all_finite = p.wacc.is_finite()
        && p.growth_rate_base.is_finite()
        && p.growth_rate_bull.is_finite()
        && p.growth_rate_bear.is_finite()
        && p.terminal_growth_rate.is_finite();
    let d2 = match reparse_ok {
        Ok(_) if all_finite => CheckResult {
            id: "D2".to_string(),
            name: "json_parse_and_schema".to_string(),
            passed: true,
            hard: true,
            severity: CheckSeverity::Hard,
            message: "all 6 LlmDcfParams fields valid and finite".to_string(),
        },
        Ok(_) => CheckResult {
            id: "D2".to_string(),
            name: "json_parse_and_schema".to_string(),
            passed: false,
            hard: true,
            severity: CheckSeverity::Hard,
            message: "non-finite numeric value in parsed LlmDcfParams".to_string(),
        },
        Err(err) => CheckResult {
            id: "D2".to_string(),
            name: "json_parse_and_schema".to_string(),
            passed: false,
            hard: true,
            severity: CheckSeverity::Hard,
            message: format!("JSON schema/parse check failed: {}", err),
        },
    };
    checks.push(d2);

    // D3: Unit confusion & sanity bounds (Hard)
    let base_ok = (-0.25..=0.60).contains(&p.growth_rate_base);
    let bull_ok = (-0.15..=0.85).contains(&p.growth_rate_bull);
    let bear_ok = (-0.50..=0.40).contains(&p.growth_rate_bear);
    let d3_pass = base_ok && bull_ok && bear_ok;
    checks.push(CheckResult {
        id: "D3".to_string(),
        name: "unit_and_sanity_bounds".to_string(),
        passed: d3_pass,
        hard: true,
        severity: CheckSeverity::Hard,
        message: if d3_pass {
            format!(
                "within sanity bounds (base={:.4}, bull={:.4}, bear={:.4})",
                p.growth_rate_base, p.growth_rate_bull, p.growth_rate_bear
            )
        } else {
            format!(
                "out of sanity bounds (base={:.4} in [-0.25,0.60], bull={:.4} in [-0.15,0.85], bear={:.4} in [-0.50,0.40])",
                p.growth_rate_base, p.growth_rate_bull, p.growth_rate_bear
            )
        },
    });

    // D4: Ordering constraint bull >= base >= bear (Hard)
    let d4_pass = all_finite
        && p.growth_rate_bull >= p.growth_rate_base
        && p.growth_rate_base >= p.growth_rate_bear;
    checks.push(CheckResult {
        id: "D4".to_string(),
        name: "scenario_ordering".to_string(),
        passed: d4_pass,
        hard: true,
        severity: CheckSeverity::Hard,
        message: if d4_pass {
            format!(
                "bull ({:.4}) >= base ({:.4}) >= bear ({:.4})",
                p.growth_rate_bull, p.growth_rate_base, p.growth_rate_bear
            )
        } else {
            format!(
                "ordering violated: bull={:.4}, base={:.4}, bear={:.4}",
                p.growth_rate_bull, p.growth_rate_base, p.growth_rate_bear
            )
        },
    });

    // D5: Downstream DCF calculation health (Hard)
    let dcf_out = dcf::calculate(&DcfInput {
        cash_and_equivalents: financials.cash_and_short_term_investments,
        total_debt: financials.total_debt,
        free_cash_flow: financials.free_cash_flow,
        shares_outstanding: financials.shares_outstanding,
        wacc: raw_output.auto_wacc,
        growth_rate_base: p.growth_rate_base,
        growth_rate_bull: p.growth_rate_bull,
        growth_rate_bear: p.growth_rate_bear,
        terminal_growth_rate: raw_output.auto_terminal_growth,
    });
    let d5_pass = dcf_out.net_cash.is_finite()
        && dcf_out.base_price.is_finite()
        && dcf_out.bull_price.is_finite()
        && dcf_out.bear_price.is_finite()
        && dcf_out.bull_price >= dcf_out.base_price
        && dcf_out.base_price >= dcf_out.bear_price
        && dcf_out.bear_price >= 0.0;
    checks.push(CheckResult {
        id: "D5".to_string(),
        name: "downstream_dcf_health".to_string(),
        passed: d5_pass,
        hard: true,
        severity: CheckSeverity::Hard,
        message: if d5_pass {
            format!(
                "DCF prices valid: bull=${:.2}, base=${:.2}, bear=${:.2}",
                dcf_out.bull_price, dcf_out.base_price, dcf_out.bear_price
            )
        } else {
            format!(
                "DCF prices invalid: bull=${:.2}, base=${:.2}, bear=${:.2}",
                dcf_out.bull_price, dcf_out.base_price, dcf_out.bear_price
            )
        },
    });

    // D6: Minimum spread (Soft)
    let upper_spread = p.growth_rate_bull - p.growth_rate_base;
    let lower_spread = p.growth_rate_base - p.growth_rate_bear;
    let d6_pass = upper_spread.is_finite()
        && lower_spread.is_finite()
        && upper_spread + EPSILON >= expected.min_spread
        && lower_spread + EPSILON >= expected.min_spread;
    checks.push(CheckResult {
        id: "D6".to_string(),
        name: "min_spread".to_string(),
        passed: d6_pass,
        hard: false,
        severity: CheckSeverity::Soft,
        message: if d6_pass {
            format!(
                "spreads ok (bull-base={:.2}%pt, base-bear={:.2}%pt, min={:.2}%pt)",
                upper_spread * 100.0,
                lower_spread * 100.0,
                expected.min_spread * 100.0
            )
        } else {
            format!(
                "spread narrower than min {:.2}%pt (bull-base={:.2}%pt, base-bear={:.2}%pt)",
                expected.min_spread * 100.0,
                upper_spread * 100.0,
                lower_spread * 100.0
            )
        },
    });

    // D7: Golden range fit (> 5%pt edge deviation = Hard; <= 5%pt out of range = Soft)
    let base_dev = range_deviation_pp(p.growth_rate_base, expected.growth_rate_base_range);
    let bull_dev = range_deviation_pp(p.growth_rate_bull, expected.growth_rate_bull_range);
    let bear_dev = range_deviation_pp(p.growth_rate_bear, expected.growth_rate_bear_range);
    let base_in = base_dev <= EPSILON;
    let bull_in = bull_dev <= EPSILON;
    let bear_in = bear_dev <= EPSILON;
    let fitted_scenarios = usize::from(base_in) + usize::from(bull_in) + usize::from(bear_in);
    let max_dev = base_dev.max(bull_dev).max(bear_dev);
    let range_deviations = RangeDeviations {
        base_in_range: base_in,
        bull_in_range: bull_in,
        bear_in_range: bear_in,
        base_deviation_pp: round_two(base_dev),
        bull_deviation_pp: round_two(bull_dev),
        bear_deviation_pp: round_two(bear_dev),
        max_deviation_pp: round_two(max_dev),
        fitted_scenarios,
        total_scenarios: 3,
    };
    let d7_hard_fail = max_dev > HARD_RANGE_DEVIATION_PP + EPSILON;
    let d7_all_in = fitted_scenarios == 3;
    checks.push(CheckResult {
        id: "D7".to_string(),
        name: "golden_range_fit".to_string(),
        passed: d7_all_in,
        hard: d7_hard_fail,
        severity: if d7_hard_fail {
            CheckSeverity::Hard
        } else {
            CheckSeverity::Soft
        },
        message: if d7_all_in {
            "all 3 scenarios within golden expected ranges".to_string()
        } else if d7_hard_fail {
            format!(
                "hard range deviation > {:.1}%pt (max={:.2}%pt; base={:.2}%pt, bull={:.2}%pt, bear={:.2}%pt)",
                HARD_RANGE_DEVIATION_PP, max_dev, base_dev, bull_dev, bear_dev
            )
        } else {
            format!(
                "outside golden range within {:.1}%pt tolerance (max={:.2}%pt; base={:.2}%pt, bull={:.2}%pt, bear={:.2}%pt)",
                HARD_RANGE_DEVIATION_PP, max_dev, base_dev, bull_dev, bear_dev
            )
        },
    });

    // D8a: reasoning_ja non-empty & contains Japanese characters (Hard)
    let reasoning_trimmed = p.reasoning_ja.trim();
    let d8_hard_pass = !reasoning_trimmed.is_empty() && contains_japanese(reasoning_trimmed);
    checks.push(CheckResult {
        id: "D8a".to_string(),
        name: "reasoning_ja_non_empty_japanese".to_string(),
        passed: d8_hard_pass,
        hard: true,
        severity: CheckSeverity::Hard,
        message: if d8_hard_pass {
            "reasoning_ja is non-empty Japanese text".to_string()
        } else {
            "reasoning_ja is empty or contains no Japanese characters".to_string()
        },
    });

    // D8b: reasoning_ja length (150..=600 chars) & no JPY currency markers (Soft)
    let char_count = reasoning_trimmed.chars().count();
    let len_ok = (150..=600).contains(&char_count);
    let has_jpy = reasoning_trimmed.contains('¥')
        || reasoning_trimmed.contains('￥')
        || reasoning_trimmed.contains('円');
    let d8_soft_pass = len_ok && !has_jpy;
    let mut d8_soft_notes = Vec::new();
    if !len_ok {
        d8_soft_notes.push(format!("length {} chars outside [150, 600]", char_count));
    }
    if has_jpy {
        d8_soft_notes.push("contains JPY currency marker (¥/円)".to_string());
    }
    checks.push(CheckResult {
        id: "D8b".to_string(),
        name: "reasoning_ja_length_and_currency".to_string(),
        passed: d8_soft_pass,
        hard: false,
        severity: CheckSeverity::Soft,
        message: if d8_soft_pass {
            format!("length {} chars in [150, 600], USD-only", char_count)
        } else {
            d8_soft_notes.join("; ")
        },
    });

    // D8c: Code fence presence (Info)
    let has_fence = raw_output.raw_response.contains("```") || p.reasoning_ja.contains("```");
    checks.push(CheckResult {
        id: "D8c".to_string(),
        name: "reasoning_ja_no_code_fence".to_string(),
        passed: !has_fence,
        hard: false,
        severity: CheckSeverity::Info,
        message: if has_fence {
            "code fence (```) present in response".to_string()
        } else {
            "no code fence present".to_string()
        },
    });

    let hard_pass = checks.iter().all(|c| !c.hard || c.passed);
    let soft_warnings = checks
        .iter()
        .filter(|c| c.severity == CheckSeverity::Soft && !c.passed)
        .count();

    DeterministicEval {
        checks,
        hard_pass,
        soft_warnings,
        range_deviations,
        dcf_output: Some(dcf_out),
    }
}

fn build_judge_user_prompt(
    case: &GoldenDcfCase,
    raw_output: &RawDcfOutput,
    dcf_output: Option<&DcfOutput>,
) -> String {
    let fin = &case.financials;
    let net_cash = fin.cash_and_short_term_investments - fin.total_debt;
    let news_text = case
        .news
        .iter()
        .take(5)
        .map(|n| format!("- [{}] {}: {}", n.published_date, n.title, n.text))
        .collect::<Vec<_>>()
        .join("\n");

    let dcf_summary = match dcf_output {
        Some(out) => format!(
            "base_price=${:.2}, bull_price=${:.2}, bear_price=${:.2}",
            out.base_price, out.bull_price, out.bear_price
        ),
        None => "N/A".to_string(),
    };

    let req_points = case
        .expected
        .required_reasoning_points
        .iter()
        .map(|p| format!("- {}", p))
        .collect::<Vec<_>>()
        .join("\n");

    let forbidden = case
        .expected
        .forbidden_claims
        .iter()
        .map(|f| format!("- {}", f))
        .collect::<Vec<_>>()
        .join("\n");

    // Deliberately omit SUT model name to avoid self-preference / model bias.
    format!(
        "## 評価対象ケース\n\
         - ケースID: {}\n\
         - カテゴリ: {}\n\
         - スナップショット基準日: {}\n\n\
         ## SUTへの元入力（財務データ・逆算DCF・ニュース）\n\
         - 銘柄: {} ({})\n\
         - 現在株価: ${:.2}\n\
         - 現金及び短期投資(USD): ${:.0}\n\
         - 有利子負債合計(USD): ${:.0}\n\
         - ネットキャッシュ(USD): ${:.0}\n\
         - 直近基準FCF(USD): ${:.0}\n\
         - 過去FCF推移(USD・新しい順): {:?}\n\
         - 過去売上推移(USD・新しい順): {:?}\n\
         - 希薄化後発行済株式数: {:.0}\n\
         - EPS実績 / 予想: {:?} / {:?}\n\
         - Beta: {:?}, Rf: {:?}, 実効税率: {:?}, 支払利息: {:?}\n\
         - CAPM自走算出WACC (auto_wacc): {:.4}\n\
         - 自走算出永久成長率 (auto_terminal_growth): {:.4}\n\
         - 逆算DCF市場織り込み成長率 (implied_growth_rate): {:?}\n\
         - ニュース:\n{}\n\n\
         ## SUTの実出力\n\
         - growth_rate_base: {:.4}\n\
         - growth_rate_bull: {:.4}\n\
         - growth_rate_bear: {:.4}\n\
         - 参考: 下流DCF算出株価 ({})\n\
         - reasoning_ja:\n{}\n\n\
         ## ゴールデン期待基準\n\
         - growth_rate_base_range: [{:.4}, {:.4}]\n\
         - growth_rate_bull_range: [{:.4}, {:.4}]\n\
         - growth_rate_bear_range: [{:.4}, {:.4}]\n\
         - min_spread: {:.4}\n\
         - required_reasoning_points:\n{}\n\
         - forbidden_claims:\n{}\n",
        case.id,
        case.category,
        case.as_of_date,
        fin.ticker,
        fin.company_name,
        fin.current_price,
        fin.cash_and_short_term_investments,
        fin.total_debt,
        net_cash,
        fin.free_cash_flow,
        fin.fcf_history,
        fin.revenue_history,
        fin.shares_outstanding,
        fin.eps_actual,
        fin.eps_estimated,
        fin.beta,
        fin.risk_free_rate,
        fin.effective_tax_rate,
        fin.interest_expense,
        raw_output.auto_wacc,
        raw_output.auto_terminal_growth,
        raw_output.implied_growth_rate,
        news_text,
        raw_output.parsed.growth_rate_base,
        raw_output.parsed.growth_rate_bull,
        raw_output.parsed.growth_rate_bear,
        dcf_summary,
        raw_output.parsed.reasoning_ja,
        case.expected.growth_rate_base_range[0],
        case.expected.growth_rate_base_range[1],
        case.expected.growth_rate_bull_range[0],
        case.expected.growth_rate_bull_range[1],
        case.expected.growth_rate_bear_range[0],
        case.expected.growth_rate_bear_range[1],
        case.expected.min_spread,
        req_points,
        forbidden,
    )
}

fn parse_judge_response(raw: &str) -> Result<JudgeResponse> {
    let cleaned = sanitize_json_response(raw);
    let parsed: JudgeResponse = serde_json::from_str(&cleaned)
        .with_context(|| format!("Failed to parse judge JSON response: {}", cleaned))?;

    for (axis_name, axis) in [
        ("growth_plausibility", &parsed.growth_plausibility),
        ("financial_consistency", &parsed.financial_consistency),
        ("reasoning_quality", &parsed.reasoning_quality),
    ] {
        if !(1..=5).contains(&axis.score) {
            bail!(
                "Judge axis '{}' score {} out of valid 1..=5 range",
                axis_name,
                axis.score
            );
        }
        if axis.reason_ja.trim().is_empty() {
            bail!("Judge axis '{}' reason_ja must not be empty", axis_name);
        }
    }

    Ok(parsed)
}

fn aggregate_axis(scores: &[u8]) -> AxisAggregate {
    if scores.is_empty() {
        return AxisAggregate {
            avg: None,
            min: None,
            max: None,
            low_score_count: 0,
            evaluated_count: 0,
        };
    }
    let sum: u64 = scores.iter().map(|&s| u64::from(s)).sum();
    let avg = round_two((sum as f64) / (scores.len() as f64));
    let min = scores.iter().copied().min();
    let max = scores.iter().copied().max();
    let low_score_count = scores.iter().filter(|&&s| s <= 2).count();
    AxisAggregate {
        avg: Some(avg),
        min,
        max,
        low_score_count,
        evaluated_count: scores.len(),
    }
}

fn compute_aggregates_and_gate(
    cases: &[CaseReport],
    is_mock: bool,
) -> (SuiteAggregates, GateVerdict) {
    let total_cases = cases.len();
    let hard_pass_cases = cases.iter().filter(|c| c.det_hard_pass).count();
    let hard_failure_cases = total_cases.saturating_sub(hard_pass_cases);
    let hard_pass_rate = if total_cases > 0 {
        round_two((hard_pass_cases as f64 / total_cases as f64) * 100.0) / 100.0
    } else {
        0.0
    };
    let total_soft_warnings: usize = cases.iter().map(|c| c.det_soft_warnings).sum();

    let total_scenarios = total_cases * 3;
    let fitted_scenarios: usize = cases
        .iter()
        .map(|c| {
            c.range_deviations
                .as_ref()
                .map(|r| r.fitted_scenarios)
                .unwrap_or(0)
        })
        .sum();
    let range_fit_rate = if total_scenarios > 0 {
        (fitted_scenarios as f64) / (total_scenarios as f64)
    } else {
        0.0
    };
    let case_all_in_range_count = cases
        .iter()
        .filter(|c| {
            c.range_deviations
                .as_ref()
                .map(|r| r.fitted_scenarios == 3)
                .unwrap_or(false)
        })
        .count();
    let case_range_fit_rate = if total_cases > 0 {
        (case_all_in_range_count as f64) / (total_cases as f64)
    } else {
        0.0
    };
    let max_range_deviation_pp = cases
        .iter()
        .filter_map(|c| c.range_deviations.as_ref().map(|r| r.max_deviation_pp))
        .fold(0.0_f64, f64::max);

    let mut gp_scores = Vec::new();
    let mut fc_scores = Vec::new();
    let mut rq_scores = Vec::new();
    let mut judged_cases = 0usize;
    let mut judge_skipped_cases = 0usize;
    let mut judge_infra_error_cases = 0usize;
    let mut sut_infra_error_cases = 0usize;

    for c in cases {
        if c.infra_error && c.measured_growth_rates.is_none() {
            sut_infra_error_cases += 1;
        }
        match c.judge_status.as_str() {
            "evaluated" => {
                if let Some(j) = &c.judge {
                    judged_cases += 1;
                    gp_scores.push(j.growth_plausibility.score);
                    fc_scores.push(j.financial_consistency.score);
                    rq_scores.push(j.reasoning_quality.score);
                }
            }
            "infra_error" => {
                judge_infra_error_cases += 1;
            }
            _ => {
                judge_skipped_cases += 1;
            }
        }
    }

    let growth_plausibility = aggregate_axis(&gp_scores);
    let financial_consistency = aggregate_axis(&fc_scores);
    let reasoning_quality = aggregate_axis(&rq_scores);

    let overall_judge_avg = match (
        growth_plausibility.avg,
        financial_consistency.avg,
        reasoning_quality.avg,
    ) {
        (Some(a), Some(b), Some(c)) => Some(round_two((a + b + c) / 3.0)),
        _ => None,
    };

    let aggregates = SuiteAggregates {
        total_cases,
        hard_pass_cases,
        hard_failure_cases,
        hard_pass_rate,
        total_soft_warnings,
        fitted_scenarios,
        total_scenarios,
        range_fit_rate: round_two(range_fit_rate * 10000.0) / 10000.0,
        case_all_in_range_count,
        case_range_fit_rate: round_two(case_range_fit_rate * 10000.0) / 10000.0,
        max_range_deviation_pp: round_two(max_range_deviation_pp),
        judged_cases,
        judge_skipped_cases,
        judge_infra_error_cases,
        sut_infra_error_cases,
        growth_plausibility,
        financial_consistency,
        reasoning_quality,
        overall_judge_avg,
    };

    if is_mock {
        return (
            aggregates,
            GateVerdict {
                status: "MOCK_SMOKE".to_string(),
                passed: true,
                reasons: vec![
                    "Mock mode executed with fallback SUT outputs; judge skipped and live gate bypassed (exit 0)."
                        .to_string(),
                ],
            },
        );
    }

    let mut reasons = Vec::new();

    if aggregates.hard_failure_cases > 0 {
        reasons.push(format!(
            "Deterministic hard failures: {} case(s) failed (required: 0)",
            aggregates.hard_failure_cases
        ));
    }

    if range_fit_rate + EPSILON < GATE_MIN_RANGE_FIT_RATE {
        reasons.push(format!(
            "Range-fit rate {:.1}% is below {:.0}% ({}/{} scenarios)",
            range_fit_rate * 100.0,
            GATE_MIN_RANGE_FIT_RATE * 100.0,
            fitted_scenarios,
            total_scenarios
        ));
    }

    if max_range_deviation_pp > HARD_RANGE_DEVIATION_PP + EPSILON {
        reasons.push(format!(
            "Max range deviation {:.2}%pt exceeds {:.1}%pt hard limit",
            max_range_deviation_pp, HARD_RANGE_DEVIATION_PP
        ));
    }

    if judge_infra_error_cases > 0 {
        reasons.push(format!(
            "Judge infra/parse error occurred on {} case(s)",
            judge_infra_error_cases
        ));
    }

    for (axis_name, agg) in [
        ("growth_plausibility", &aggregates.growth_plausibility),
        ("financial_consistency", &aggregates.financial_consistency),
        ("reasoning_quality", &aggregates.reasoning_quality),
    ] {
        match agg.avg {
            Some(avg) if avg + EPSILON < GATE_MIN_AXIS_AVG => {
                reasons.push(format!(
                    "Judge axis '{}' avg {:.2} is below {:.1}",
                    axis_name, avg, GATE_MIN_AXIS_AVG
                ));
            }
            None => {
                reasons.push(format!("Judge axis '{}' has no evaluated cases", axis_name));
            }
            _ => {}
        }
    }

    match aggregates.financial_consistency.min {
        Some(min_score) if min_score < GATE_MIN_FINANCIAL_CONSISTENCY => {
            reasons.push(format!(
                "Judge axis 'financial_consistency' min score {} is below {}",
                min_score, GATE_MIN_FINANCIAL_CONSISTENCY
            ));
        }
        None => {
            reasons.push("Judge axis 'financial_consistency' has no min score".to_string());
        }
        _ => {}
    }

    let passed = reasons.is_empty();
    let verdict = GateVerdict {
        status: if passed {
            "PASS".to_string()
        } else {
            "FAIL".to_string()
        },
        passed,
        reasons,
    };

    (aggregates, verdict)
}

fn all_cases_failed_infra(cases: &[CaseReport], is_mock: bool) -> bool {
    if is_mock || cases.is_empty() {
        return false;
    }
    let total = cases.len();
    let sut_infra = cases
        .iter()
        .filter(|c| c.infra_error && c.measured_growth_rates.is_none())
        .count();
    if sut_infra == total {
        return true;
    }

    let judge_attempted = cases
        .iter()
        .filter(|c| c.judge_status == "evaluated" || c.judge_status == "infra_error")
        .count();
    let judge_infra = cases
        .iter()
        .filter(|c| c.judge_status == "infra_error")
        .count();

    judge_attempted > 0 && judge_infra == judge_attempted
}

fn format_opt_f64(val: Option<f64>) -> String {
    val.map(|v| format!("{:.2}", v))
        .unwrap_or_else(|| "-".to_string())
}

fn format_opt_u8(val: Option<u8>) -> String {
    val.map(|v| v.to_string())
        .unwrap_or_else(|| "-".to_string())
}

fn render_markdown_report(report: &EvalReport) -> String {
    let mut md = String::new();
    let status_badge = match report.gate.status.as_str() {
        "PASS" => "PASS",
        "MOCK_SMOKE" => "MOCK SMOKE",
        _ => "FAIL",
    };

    md.push_str(&format!(
        "# DCF LLM Evaluation Report ({})\n\n",
        status_badge
    ));

    md.push_str("## Meta\n\n");
    md.push_str("| Key | Value |\n|---|---|\n");
    md.push_str(&format!("| Suite | `{}` |\n", report.meta.suite));
    md.push_str(&format!(
        "| Mode | `{}` |\n",
        if report.meta.mock { "mock" } else { "live" }
    ));
    md.push_str(&format!(
        "| SUT Model | `{}` (resolved: `{}`) |\n",
        report.meta.sut_model, report.meta.sut_model_resolved
    ));
    md.push_str(&format!(
        "| Judge Model | `{}` |\n",
        report.meta.judge_model
    ));
    md.push_str(&format!(
        "| Rubric | `{}` (`{}`, sha256: `{}`) |\n",
        report.meta.rubric_version, report.meta.rubric_path, report.meta.rubric_sha256_short
    ));
    md.push_str(&format!(
        "| Golden Set | `{}` ({} cases) |\n",
        report.meta.golden_path, report.meta.golden_case_count
    ));
    md.push_str(&format!(
        "| Runs per Case | {} |\n",
        report.meta.runs_per_case
    ));
    md.push_str(&format!(
        "| Timestamp (UTC) | {} |\n",
        report.meta.timestamp_utc
    ));
    md.push_str(&format!(
        "| Gate Verdict | **{}** |\n\n",
        report.gate.status
    ));

    if !report.gate.reasons.is_empty() {
        md.push_str("### Gate Notes / Failure Reasons\n\n");
        for reason in &report.gate.reasons {
            md.push_str(&format!("- {}\n", reason));
        }
        md.push('\n');
    }

    let agg = &report.aggregates;
    md.push_str("## Suite Summary\n\n");
    md.push_str("| Metric | Value | Gate Requirement |\n|---|---|---|\n");
    md.push_str(&format!(
        "| Deterministic Hard Pass | {}/{} ({:.1}%) | 100% (0 hard failures) |\n",
        agg.hard_pass_cases,
        agg.total_cases,
        agg.hard_pass_rate * 100.0
    ));
    md.push_str(&format!(
        "| Range Fit Rate (Scenarios) | {}/{} ({:.1}%) | >= 80.0% |\n",
        agg.fitted_scenarios,
        agg.total_scenarios,
        agg.range_fit_rate * 100.0
    ));
    md.push_str(&format!(
        "| Range Fit Rate (All-3 Cases) | {}/{} ({:.1}%) | (informational) |\n",
        agg.case_all_in_range_count,
        agg.total_cases,
        agg.case_range_fit_rate * 100.0
    ));
    md.push_str(&format!(
        "| Max Range Deviation | {:.2}%pt | <= 5.0%pt |\n",
        agg.max_range_deviation_pp
    ));
    md.push_str(&format!(
        "| Deterministic Soft Warnings | {} | (warning only) |\n",
        agg.total_soft_warnings
    ));
    md.push_str(&format!(
        "| Judge `growth_plausibility` | avg {}, min {}, low(<=2): {} | avg >= 3.5 |\n",
        format_opt_f64(agg.growth_plausibility.avg),
        format_opt_u8(agg.growth_plausibility.min),
        agg.growth_plausibility.low_score_count
    ));
    md.push_str(&format!(
        "| Judge `financial_consistency` | avg {}, min {}, low(<=2): {} | avg >= 3.5, min >= 3 |\n",
        format_opt_f64(agg.financial_consistency.avg),
        format_opt_u8(agg.financial_consistency.min),
        agg.financial_consistency.low_score_count
    ));
    md.push_str(&format!(
        "| Judge `reasoning_quality` | avg {}, min {}, low(<=2): {} | avg >= 3.5 |\n",
        format_opt_f64(agg.reasoning_quality.avg),
        format_opt_u8(agg.reasoning_quality.min),
        agg.reasoning_quality.low_score_count
    ));
    md.push_str(&format!(
        "| Overall Judge Avg | {} (judged: {}, skipped: {}, infra_err: {}) | — |\n\n",
        format_opt_f64(agg.overall_judge_avg),
        agg.judged_cases,
        agg.judge_skipped_cases,
        agg.judge_infra_error_cases
    ));

    md.push_str("## Per-Case Results\n\n");
    md.push_str(
        "| Case ID | Category | Ticker | Base / Bull / Bear (%) | Expected Base (%) | Max Dev (%pt) | Det Hard | Soft Warn | Judge (GP/FC/RQ) | Flags / Status |\n\
         |---|---|---|---|---|---|---|---|---|---|\n",
    );

    for c in &report.cases {
        let measured = match &c.measured_growth_rates {
            Some(m) => format!(
                "{:.1} / {:.1} / {:.1}",
                m.base * 100.0,
                m.bull * 100.0,
                m.bear * 100.0
            ),
            None => "N/A".to_string(),
        };
        let exp_base = format!(
            "[{:.1}, {:.1}]",
            c.expected.growth_rate_base_range[0] * 100.0,
            c.expected.growth_rate_base_range[1] * 100.0
        );
        let max_dev = c
            .range_deviations
            .as_ref()
            .map(|r| format!("{:.2}", r.max_deviation_pp))
            .unwrap_or_else(|| "N/A".to_string());
        let det_hard = if c.det_hard_pass { "PASS" } else { "FAIL" };
        let judge_scores = match &c.judge {
            Some(j) => format!(
                "{} / {} / {}",
                j.growth_plausibility.score,
                j.financial_consistency.score,
                j.reasoning_quality.score
            ),
            None => format!("({})", c.judge_status),
        };
        let flags_or_status = match &c.judge {
            Some(j) if !j.critical_flags.is_empty() => j.critical_flags.join(", "),
            Some(_) => "none".to_string(),
            None => c
                .judge_skip_reason
                .clone()
                .unwrap_or_else(|| c.judge_status.clone()),
        };

        md.push_str(&format!(
            "| `{}` | `{}` | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            c.id,
            c.category,
            c.ticker,
            measured,
            exp_base,
            max_dev,
            det_hard,
            c.det_soft_warnings,
            judge_scores,
            flags_or_status
        ));
    }

    md.push_str("\n## Case Details\n\n");
    for c in &report.cases {
        md.push_str(&format!("### `{}` ({})\n\n", c.id, c.ticker));
        if c.draft {
            md.push_str(&format!(
                "- **Golden Status**: DRAFT (reviewer: `{}`)\n",
                c.reviewer.as_deref().unwrap_or("pending")
            ));
        }
        if let Some(dcf_out) = &c.dcf_output {
            md.push_str(&format!(
                "- **DCF Prices**: Base `${:.2}` / Bull `${:.2}` / Bear `${:.2}` (auto WACC: {:.2}%, terminal g: {:.2}%, implied g: {})\n",
                dcf_out.base_price,
                dcf_out.bull_price,
                dcf_out.bear_price,
                c.auto_wacc.unwrap_or(0.0) * 100.0,
                c.auto_terminal_growth.unwrap_or(0.0) * 100.0,
                c.implied_growth_rate
                    .map(|g| format!("{:.2}%", g * 100.0))
                    .unwrap_or_else(|| "None".to_string())
            ));
        }
        md.push_str("- **Deterministic Checks**:\n");
        for chk in &c.deterministic_checks {
            let state = if chk.passed { "PASS" } else { "FAIL" };
            let sev = match chk.severity {
                CheckSeverity::Hard => "hard",
                CheckSeverity::Soft => "soft",
                CheckSeverity::Info => "info",
            };
            md.push_str(&format!(
                "  - `{}` ({}, {}): **{}** — {}\n",
                chk.id, chk.name, sev, state, chk.message
            ));
        }
        if let Some(j) = &c.judge {
            md.push_str("- **Judge Feedback**:\n");
            md.push_str(&format!(
                "  - `growth_plausibility` ({}/5): {}\n",
                j.growth_plausibility.score, j.growth_plausibility.reason_ja
            ));
            md.push_str(&format!(
                "  - `financial_consistency` ({}/5): {}\n",
                j.financial_consistency.score, j.financial_consistency.reason_ja
            ));
            md.push_str(&format!(
                "  - `reasoning_quality` ({}/5): {}\n",
                j.reasoning_quality.score, j.reasoning_quality.reason_ja
            ));
            if !j.critical_flags.is_empty() {
                md.push_str(&format!(
                    "  - `critical_flags`: `{}`\n",
                    j.critical_flags.join("`, `")
                ));
            }
        } else if let Some(reason) = &c.judge_skip_reason {
            md.push_str(&format!("- **Judge**: `{}` ({})\n", c.judge_status, reason));
        }
        md.push('\n');
    }

    md
}

async fn run_case(
    case: &GoldenDcfCase,
    llm: &LlmClient,
    rubric: &LoadedRubric,
    judge_model: &str,
    is_mock: bool,
) -> CaseReport {
    if is_mock {
        let fallback = LlmClient::fallback_dcf_params(&case.financials);
        let implied_g = dcf::calculate_implied_growth_rate(
            case.financials.current_price,
            case.financials.cash_and_short_term_investments,
            case.financials.total_debt,
            case.financials.free_cash_flow,
            case.financials.shares_outstanding,
            fallback.wacc,
            fallback.terminal_growth_rate,
        );
        let raw_json = serde_json::to_string(&fallback).unwrap_or_default();
        let raw_output = RawDcfOutput {
            raw_response: raw_json,
            auto_wacc: fallback.wacc,
            auto_terminal_growth: fallback.terminal_growth_rate,
            implied_growth_rate: implied_g,
            parsed: fallback,
        };
        let det =
            evaluate_deterministic_checks(&case.expected, &case.financials, &raw_output, true);
        return CaseReport {
            id: case.id.clone(),
            category: case.category.clone(),
            ticker: case.financials.ticker.clone(),
            as_of_date: case.as_of_date.clone(),
            draft: case.draft,
            reviewer: case.reviewer.clone(),
            reviewed_at: case.reviewed_at.clone(),
            notes: case.notes.clone(),
            mock: true,
            measured_growth_rates: Some(MeasuredGrowthRates {
                base: raw_output.parsed.growth_rate_base,
                bull: raw_output.parsed.growth_rate_bull,
                bear: raw_output.parsed.growth_rate_bear,
            }),
            expected: case.expected.clone(),
            auto_wacc: Some(raw_output.auto_wacc),
            auto_terminal_growth: Some(raw_output.auto_terminal_growth),
            implied_growth_rate: raw_output.implied_growth_rate,
            dcf_output: det.dcf_output,
            reasoning_ja: Some(raw_output.parsed.reasoning_ja),
            deterministic_checks: det.checks,
            det_hard_pass: det.hard_pass,
            det_soft_warnings: det.soft_warnings,
            range_deviations: Some(det.range_deviations),
            judge_status: "skipped".to_string(),
            judge_skip_reason: Some("mock mode".to_string()),
            judge: None,
            infra_error: false,
        };
    }

    // Live mode: call raw, no-fallback DCF path
    let raw_output = match llm.infer_dcf_raw(&case.financials, &case.news).await {
        Ok(out) => out,
        Err(err) => {
            let err_msg = err.to_string();
            let d1 = CheckResult {
                id: "D1".to_string(),
                name: "non_fallback".to_string(),
                passed: false,
                hard: true,
                severity: CheckSeverity::Hard,
                message: format!("infer_dcf_raw failed: {}", err_msg),
            };
            return CaseReport {
                id: case.id.clone(),
                category: case.category.clone(),
                ticker: case.financials.ticker.clone(),
                as_of_date: case.as_of_date.clone(),
                draft: case.draft,
                reviewer: case.reviewer.clone(),
                reviewed_at: case.reviewed_at.clone(),
                notes: case.notes.clone(),
                mock: false,
                measured_growth_rates: None,
                expected: case.expected.clone(),
                auto_wacc: None,
                auto_terminal_growth: None,
                implied_growth_rate: None,
                dcf_output: None,
                reasoning_ja: None,
                deterministic_checks: vec![d1],
                det_hard_pass: false,
                det_soft_warnings: 0,
                range_deviations: None,
                judge_status: "skipped".to_string(),
                judge_skip_reason: Some(format!("D1 hard failure: {}", err_msg)),
                judge: None,
                infra_error: true,
            };
        }
    };

    let det = evaluate_deterministic_checks(&case.expected, &case.financials, &raw_output, false);

    let (judge_status, judge_skip_reason, judge, infra_error) = if !det.hard_pass {
        let failed_ids: Vec<String> = det
            .checks
            .iter()
            .filter(|c| c.hard && !c.passed)
            .map(|c| c.id.clone())
            .collect();
        (
            "skipped".to_string(),
            Some(format!(
                "skipped due to deterministic hard failure(s): {}",
                failed_ids.join(", ")
            )),
            None,
            false,
        )
    } else {
        let user_prompt = build_judge_user_prompt(case, &raw_output, det.dcf_output.as_ref());
        match llm
            .chat_completion_raw(judge_model, &rubric.system_prompt, &user_prompt, 0.0)
            .await
        {
            Ok(raw_judge) => match parse_judge_response(&raw_judge) {
                Ok(parsed_judge) => ("evaluated".to_string(), None, Some(parsed_judge), false),
                Err(err) => (
                    "infra_error".to_string(),
                    Some(format!("judge parse error: {}", err)),
                    None,
                    true,
                ),
            },
            Err(err) => (
                "infra_error".to_string(),
                Some(format!("judge call error: {}", err)),
                None,
                true,
            ),
        }
    };

    CaseReport {
        id: case.id.clone(),
        category: case.category.clone(),
        ticker: case.financials.ticker.clone(),
        as_of_date: case.as_of_date.clone(),
        draft: case.draft,
        reviewer: case.reviewer.clone(),
        reviewed_at: case.reviewed_at.clone(),
        notes: case.notes.clone(),
        mock: false,
        measured_growth_rates: Some(MeasuredGrowthRates {
            base: raw_output.parsed.growth_rate_base,
            bull: raw_output.parsed.growth_rate_bull,
            bear: raw_output.parsed.growth_rate_bear,
        }),
        expected: case.expected.clone(),
        auto_wacc: Some(raw_output.auto_wacc),
        auto_terminal_growth: Some(raw_output.auto_terminal_growth),
        implied_growth_rate: raw_output.implied_growth_rate,
        dcf_output: det.dcf_output,
        reasoning_ja: Some(raw_output.parsed.reasoning_ja),
        deterministic_checks: det.checks,
        det_hard_pass: det.hard_pass,
        det_soft_warnings: det.soft_warnings,
        range_deviations: Some(det.range_deviations),
        judge_status,
        judge_skip_reason,
        judge,
        infra_error,
    }
}

async fn run_eval() -> Result<u8> {
    let args = parse_cli_args(env::args())?;
    if args.show_help {
        print_usage();
        return Ok(0);
    }

    if args.runs > 1 {
        eprintln!(
            "Note: --runs {} requested, but MVP executes N=1 per case (recording requested runs).",
            args.runs
        );
    }

    let cfg = build_eval_config(&args);
    let is_mock = args.mock || cfg.is_llm_mock();
    let sut_model_resolved = resolve_sut_model_display(&cfg);

    let cases = load_golden_cases(&args.golden_path)?;
    let rubric = load_rubric(&args.rubric_path)?;
    let llm = LlmClient::new(cfg.clone());

    println!(
        "Running DCF eval suite (mode={}, cases={}, sut={}, judge={}, rubric={}@{})",
        if is_mock { "mock" } else { "live" },
        cases.len(),
        sut_model_resolved,
        args.judge_model,
        rubric.version,
        rubric.sha256_short
    );

    let mut case_reports = Vec::with_capacity(cases.len());
    for case in &cases {
        let report = run_case(case, &llm, &rubric, &args.judge_model, is_mock).await;
        println!(
            "  [{}] {} | hard_pass={} | soft_warns={} | judge={}",
            report.id,
            report.ticker,
            report.det_hard_pass,
            report.det_soft_warnings,
            report.judge_status
        );
        case_reports.push(report);
    }

    let (aggregates, gate) = compute_aggregates_and_gate(&case_reports, is_mock);

    let report = EvalReport {
        meta: ReportMeta {
            suite: args.suite.clone(),
            sut_model: cfg.llm_model.clone(),
            sut_model_resolved,
            judge_model: args.judge_model.clone(),
            rubric_path: args.rubric_path.display().to_string(),
            rubric_version: rubric.version.clone(),
            rubric_sha256_short: rubric.sha256_short.clone(),
            rubric_sha256: rubric.sha256_full.clone(),
            golden_path: args.golden_path.display().to_string(),
            golden_case_count: cases.len(),
            runs_per_case: args.runs,
            timestamp_utc: Utc::now().to_rfc3339(),
            mock: is_mock,
        },
        aggregates,
        gate: gate.clone(),
        cases: case_reports,
    };

    fs::create_dir_all(&args.out_dir).with_context(|| {
        format!(
            "Failed to create output directory {}",
            args.out_dir.display()
        )
    })?;

    let json_path = args.out_dir.join("dcf_eval_report.json");
    let md_path = args.out_dir.join("dcf_eval_report.md");

    let json_text =
        serde_json::to_string_pretty(&report).context("Failed to serialize JSON report")?;
    fs::write(&json_path, json_text)
        .with_context(|| format!("Failed to write {}", json_path.display()))?;

    let md_text = render_markdown_report(&report);
    fs::write(&md_path, md_text)
        .with_context(|| format!("Failed to write {}", md_path.display()))?;

    println!(
        "Reports written:\n  - {}\n  - {}\nGate verdict: {}",
        json_path.display(),
        md_path.display(),
        report.gate.status
    );

    if is_mock {
        return Ok(0);
    }

    if all_cases_failed_infra(&report.cases, false) {
        eprintln!("All evaluated cases failed at infrastructure level.");
        return Ok(2);
    }

    if report.gate.passed {
        Ok(0)
    } else {
        Ok(1)
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run_eval().await {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("Eval runner infra error: {:#}", err);
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_financials() -> StockFinancials {
        StockFinancials {
            ticker: "MSFT".to_string(),
            company_name: "Microsoft Corporation".to_string(),
            current_price: 420.0,
            cash_and_short_term_investments: 75_500_000_000.0,
            total_debt: 67_100_000_000.0,
            free_cash_flow: 74_000_000_000.0,
            fcf_history: vec![74_000_000_000.0, 67_000_000_000.0, 59_500_000_000.0],
            revenue_history: vec![245_100_000_000.0, 211_900_000_000.0, 198_300_000_000.0],
            shares_outstanding: 7_430_000_000.0,
            latest_earnings_date: None,
            eps_actual: Some(3.30),
            eps_estimated: Some(3.10),
            beta: Some(0.90),
            risk_free_rate: Some(0.043),
            effective_tax_rate: Some(0.18),
            interest_expense: Some(2_900_000_000.0),
        }
    }

    fn sample_expected() -> ExpectedDcf {
        ExpectedDcf {
            growth_rate_base_range: [0.09, 0.16],
            growth_rate_bull_range: [0.13, 0.24],
            growth_rate_bear_range: [0.04, 0.11],
            min_spread: 0.02,
            required_reasoning_points: vec!["FCF推移".to_string()],
            forbidden_claims: vec!["円建て表記".to_string()],
        }
    }

    fn sample_japanese_reasoning() -> String {
        "Microsoftはクラウド事業Azureと法人向けソフトウェアの高い継続収益に支えられ、売上高$245.1B・直近FCF$74.0Bと極めて高いキャッシュ創出力を維持している。現金及び短期投資が有利子負債を上回るネットキャッシュ財務であり、CAPMによるWACC8.0%前後・永久成長率3.0%程度が妥当。逆算DCFの市場織り込み成長率と比較しつつ、AIデータセンター向け設備投資増による短期的なFCF圧迫リスクを織り込み、今後5年間の基本成長率を12.0%（強気18.0%、弱気7.0%）と設定した。".to_string()
    }

    fn build_raw_output(params: LlmDcfParams) -> Result<RawDcfOutput> {
        let raw_response = serde_json::to_string(&params)?;
        Ok(RawDcfOutput {
            raw_response,
            parsed: params,
            auto_wacc: 0.080,
            auto_terminal_growth: 0.030,
            implied_growth_rate: Some(0.135),
        })
    }

    #[test]
    fn test_valid_synthetic_output_passes_all_checks() -> Result<()> {
        let fin = sample_financials();
        let exp = sample_expected();
        let params = LlmDcfParams {
            wacc: 0.080,
            growth_rate_base: 0.12,
            growth_rate_bull: 0.18,
            growth_rate_bear: 0.07,
            terminal_growth_rate: 0.030,
            reasoning_ja: sample_japanese_reasoning(),
        };
        let raw = build_raw_output(params)?;

        let eval = evaluate_deterministic_checks(&exp, &fin, &raw, false);
        assert!(eval.hard_pass, "expected all hard checks to pass");
        assert_eq!(eval.soft_warnings, 0, "expected zero soft warnings");
        assert_eq!(eval.range_deviations.fitted_scenarios, 3);
        assert!(eval.dcf_output.is_some());
        Ok(())
    }

    #[test]
    fn test_ordering_violation_is_hard_fail() -> Result<()> {
        let fin = sample_financials();
        let exp = sample_expected();
        let params = LlmDcfParams {
            wacc: 0.080,
            growth_rate_base: 0.15,
            growth_rate_bull: 0.12, // bull < base -> D4 violation
            growth_rate_bear: 0.07,
            terminal_growth_rate: 0.030,
            reasoning_ja: sample_japanese_reasoning(),
        };
        let raw = build_raw_output(params)?;

        let eval = evaluate_deterministic_checks(&exp, &fin, &raw, false);
        assert!(!eval.hard_pass);
        let d4 = eval.checks.iter().find(|c| c.id == "D4");
        assert!(matches!(d4, Some(c) if c.hard && !c.passed));
        Ok(())
    }

    #[test]
    fn test_unit_confusion_is_hard_fail() -> Result<()> {
        let fin = sample_financials();
        let exp = sample_expected();
        let params = LlmDcfParams {
            wacc: 0.080,
            growth_rate_base: 12.0, // percent instead of decimal
            growth_rate_bull: 18.0,
            growth_rate_bear: 6.0,
            terminal_growth_rate: 0.030,
            reasoning_ja: sample_japanese_reasoning(),
        };
        let raw = build_raw_output(params)?;

        let eval = evaluate_deterministic_checks(&exp, &fin, &raw, false);
        assert!(!eval.hard_pass);
        let d3 = eval.checks.iter().find(|c| c.id == "D3");
        assert!(matches!(d3, Some(c) if c.hard && !c.passed));
        Ok(())
    }

    #[test]
    fn test_range_deviation_gt_5pp_is_hard_and_le_5pp_is_soft() -> Result<()> {
        let fin = sample_financials();
        let exp = sample_expected();

        // 6 percentage points above base max (0.16 + 0.06 = 0.22) -> hard fail
        let hard_params = LlmDcfParams {
            wacc: 0.080,
            growth_rate_base: 0.22,
            growth_rate_bull: 0.24,
            growth_rate_bear: 0.07,
            terminal_growth_rate: 0.030,
            reasoning_ja: sample_japanese_reasoning(),
        };
        let eval_hard =
            evaluate_deterministic_checks(&exp, &fin, &build_raw_output(hard_params)?, false);
        assert!(!eval_hard.hard_pass);
        let d7_hard = eval_hard.checks.iter().find(|c| c.id == "D7");
        assert!(matches!(d7_hard, Some(c) if c.hard && !c.passed));
        assert!(eval_hard.range_deviations.max_deviation_pp > 5.0);

        // 2 percentage points above base max (0.16 + 0.02 = 0.18) -> soft only, hard_pass remains true
        let soft_params = LlmDcfParams {
            wacc: 0.080,
            growth_rate_base: 0.18,
            growth_rate_bull: 0.22,
            growth_rate_bear: 0.07,
            terminal_growth_rate: 0.030,
            reasoning_ja: sample_japanese_reasoning(),
        };
        let eval_soft =
            evaluate_deterministic_checks(&exp, &fin, &build_raw_output(soft_params)?, false);
        assert!(eval_soft.hard_pass);
        let d7_soft = eval_soft.checks.iter().find(|c| c.id == "D7");
        assert!(matches!(d7_soft, Some(c) if !c.hard && !c.passed));
        assert!((eval_soft.range_deviations.max_deviation_pp - 2.0).abs() < 0.01);
        Ok(())
    }

    #[test]
    fn test_fallback_contamination_detected_by_d1() -> Result<()> {
        let fin = sample_financials();
        let exp = sample_expected();
        let fallback = LlmClient::fallback_dcf_params(&fin);
        let raw = build_raw_output(fallback)?;

        // Even when is_mock=false, fallback signature in reasoning_ja triggers D1 hard fail.
        let eval_live = evaluate_deterministic_checks(&exp, &fin, &raw, false);
        assert!(!eval_live.hard_pass);
        let d1_live = eval_live.checks.iter().find(|c| c.id == "D1");
        assert!(matches!(d1_live, Some(c) if c.hard && !c.passed));

        // When is_mock=true, D1 fails with explicit "mock mode" reason.
        let eval_mock = evaluate_deterministic_checks(&exp, &fin, &raw, true);
        assert!(!eval_mock.hard_pass);
        let d1_mock = eval_mock.checks.iter().find(|c| c.id == "D1");
        assert!(matches!(d1_mock, Some(c) if c.hard && !c.passed && c.message == "mock mode"));
        Ok(())
    }

    #[test]
    fn test_sha256_known_answers() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn test_judge_json_parsing_valid_and_invalid() -> Result<()> {
        let valid_fenced = r#"```json
{
  "growth_plausibility": { "score": 4, "reason_ja": "成長率水準とシナリオ幅は財務トレンドと整合しており妥当。" },
  "financial_consistency": { "score": 5, "reason_ja": "ネットキャッシュや逆算DCFとの比較に矛盾はなく正確。" },
  "reasoning_quality": { "score": 4, "reason_ja": "必須論点を網羅し禁止主張への抵触もなく簡潔。" },
  "critical_flags": []
}
```"#;
        let parsed = parse_judge_response(valid_fenced)?;
        assert_eq!(parsed.growth_plausibility.score, 4);
        assert_eq!(parsed.financial_consistency.score, 5);
        assert_eq!(parsed.reasoning_quality.score, 4);
        assert!(parsed.critical_flags.is_empty());

        let invalid_json = "not valid json at all";
        assert!(parse_judge_response(invalid_json).is_err());

        let out_of_range = r#"{
  "growth_plausibility": { "score": 6, "reason_ja": "範囲外スコア" },
  "financial_consistency": { "score": 4, "reason_ja": "妥当" },
  "reasoning_quality": { "score": 4, "reason_ja": "妥当" },
  "critical_flags": []
}"#;
        assert!(parse_judge_response(out_of_range).is_err());

        let empty_reason = r#"{
  "growth_plausibility": { "score": 4, "reason_ja": "   " },
  "financial_consistency": { "score": 4, "reason_ja": "妥当" },
  "reasoning_quality": { "score": 4, "reason_ja": "妥当" },
  "critical_flags": []
}"#;
        assert!(parse_judge_response(empty_reason).is_err());
        Ok(())
    }

    #[test]
    fn test_rubric_front_matter_extraction() {
        let md = "---\nrubric_version: dcf-judge-v1.0\nsuite: dcf\n---\nシステムプロンプト本文";
        let (ver, body) = parse_rubric_front_matter(md);
        assert_eq!(ver, "dcf-judge-v1.0");
        assert_eq!(body, "システムプロンプト本文");
    }

    #[test]
    fn test_absolute_gate_financial_consistency_min_enforced() {
        let make_case = |id: &str, fc_score: u8| CaseReport {
            id: id.to_string(),
            category: "large_cap_quality_growth".to_string(),
            ticker: "MSFT".to_string(),
            as_of_date: "2026-11-15".to_string(),
            draft: true,
            reviewer: Some("pending".to_string()),
            reviewed_at: None,
            notes: None,
            mock: false,
            measured_growth_rates: Some(MeasuredGrowthRates {
                base: 0.12,
                bull: 0.18,
                bear: 0.07,
            }),
            expected: sample_expected(),
            auto_wacc: Some(0.08),
            auto_terminal_growth: Some(0.03),
            implied_growth_rate: Some(0.13),
            dcf_output: None,
            reasoning_ja: Some(sample_japanese_reasoning()),
            deterministic_checks: vec![],
            det_hard_pass: true,
            det_soft_warnings: 0,
            range_deviations: Some(RangeDeviations {
                base_in_range: true,
                bull_in_range: true,
                bear_in_range: true,
                base_deviation_pp: 0.0,
                bull_deviation_pp: 0.0,
                bear_deviation_pp: 0.0,
                max_deviation_pp: 0.0,
                fitted_scenarios: 3,
                total_scenarios: 3,
            }),
            judge_status: "evaluated".to_string(),
            judge_skip_reason: None,
            judge: Some(JudgeResponse {
                growth_plausibility: JudgeAxisScore {
                    score: 4,
                    reason_ja: "妥当".to_string(),
                },
                financial_consistency: JudgeAxisScore {
                    score: fc_score,
                    reason_ja: "検証".to_string(),
                },
                reasoning_quality: JudgeAxisScore {
                    score: 4,
                    reason_ja: "良好".to_string(),
                },
                critical_flags: vec![],
            }),
            infra_error: false,
        };

        // Avg financial_consistency = (5 + 5 + 2) / 3 = 4.0 >= 3.5, but min = 2 < 3 -> FAIL
        let cases_fail = vec![make_case("c1", 5), make_case("c2", 5), make_case("c3", 2)];
        let (_agg, verdict_fail) = compute_aggregates_and_gate(&cases_fail, false);
        assert!(!verdict_fail.passed);
        assert_eq!(verdict_fail.status, "FAIL");

        // All >= 3 and avg >= 3.5 -> PASS
        let cases_pass = vec![make_case("c1", 4), make_case("c2", 4), make_case("c3", 3)];
        let (_agg, verdict_pass) = compute_aggregates_and_gate(&cases_pass, false);
        assert!(verdict_pass.passed);
        assert_eq!(verdict_pass.status, "PASS");
    }
}
