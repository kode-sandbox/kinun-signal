# kinun-signal LLM 評価基盤（MVP）

`kinun-signal` の LLM 出力品質（DCF 成長率推論 `LlmClient::infer_dcf_parameters` の raw 経路）を、**スナップショット固定のゴールデンセット**、**無料の決定的チェック（D1〜D8）**、および **上位ティアモデルによる LLM-as-judge（3 軸採点）** で検証するための評価基盤です。

> **重要（ドラフト状態）**: 現在 `evals/golden/dcf_v1.jsonl` に収録されている 6 件の期待レンジ・論点は **AI 作成のドラフト（`"draft": true`, `"reviewer": "pending"`）** です。本格的な品質ゲートとして運用する前に、必ず開発者本人が各ケースの財務数値・期待レンジ・必須論点・禁止事項をレビューし、`reviewer` / `reviewed_at` を署名（および `"draft": false` に更新）してください。

---

## ディレクトリ構成

```text
evals/
├── README.md                     # 本ドキュメント
├── golden/
│   └── dcf_v1.jsonl              # DCF 評価用ゴールデンセット（MVP: 6カテゴリ × 各1件）
├── rubrics/
│   └── dcf_judge_v1.md           # DCF 用 LLM-as-judge ルーブリック＆システムプロンプト
└── results/                      # ローカル実行出力先（.gitignore 対象）
```

評価ランナー本体は本番コード（プロンプト・`sanitize_json_response`・CAPM/逆算 DCF・`dcf::calculate`）とのドリフトを防ぐため、[`backend/examples/eval_runner.rs`](../backend/examples/eval_runner.rs) として実装されています。

---

## 必要な環境変数

| 環境変数 | 必須 | 説明 |
|---|---|---|
| `EVAL_LLM_API_KEY` | ライブ実行時 | 評価専用 API キー（未設定時は `LLM_API_KEY` にフォールバック。どちらも未設定・`mock_*` の場合は自動的に Mock モードで動作） |
| `EVAL_LLM_API_BASE_URL` | 任意 | OpenAI 互換エンドポイント URL（未設定時は `LLM_API_BASE_URL` → `AppConfig` デフォルト `https://api.openai.com/v1` にフォールバック） |
| `LLM_MODEL` | 任意 | 被評価（SUT）モデル ID（デフォルト `neon`。`generativelanguage.googleapis.com` 使用時は本番同様に `gemini-4-neon` へ解決。CLI `--sut-model` で上書き可） |
| `EVAL_JUDGE_MODEL` | 任意 | Judge モデル ID（デフォルト `gemini-4-carbon`。CLI `--judge-model` で上書き可） |

---

## ローカル実行手順

**必ずリポジトリルートから実行してください**（デフォルトパス `evals/golden/dcf_v1.jsonl`, `evals/rubrics/dcf_judge_v1.md`, `evals/results` はカレントディレクトリ基準で解決されます）。

### 1. Mock スモーク実行（API キー不要・課金なし・ネットワーク不要）

```bash
cargo run --manifest-path backend/Cargo.toml --example eval_runner -- \
  --suite dcf \
  --mock \
  --out evals/results
```

- 外部 API は一切呼ばず、本番フォールバック（`LlmClient::fallback_dcf_params`）を SUT 出力として使用します。
- 各ケースは `mock: true`、D1 は `"mock mode"` として記録され、Judge 呼び出しはスキップされます。
- レポート（`evals/results/dcf_eval_report.json` / `dcf_eval_report.md`）が出力され、終了コード `0` で終了します。

### 2. ライブ実行（実 LLM + LLM-as-judge）

```bash
EVAL_LLM_API_KEY="<your-eval-key>" \
EVAL_LLM_API_BASE_URL="https://generativelanguage.googleapis.com/v1beta/openai/" \
EVAL_JUDGE_MODEL="gemini-4-carbon" \
cargo run --manifest-path backend/Cargo.toml --example eval_runner -- \
  --suite dcf \
  --golden evals/golden/dcf_v1.jsonl \
  --out evals/results \
  --runs 1
```

### 主な CLI オプション

- `--suite dcf`: 実行スイート（MVP では `dcf` のみサポート）
- `--golden <path>`: ゴールデン JSONL パス（既定: `evals/golden/dcf_v1.jsonl`）
- `--out <dir>`: レポート出力ディレクトリ（既定: `evals/results`）
- `--runs 1`: ケースあたり実行回数（MVP では `1` を記録・実行）
- `--sut-model <id>`: SUT モデルを上書き
- `--judge-model <id>`: Judge モデルを上書き（既定: `EVAL_JUDGE_MODEL` または `gemini-4-carbon`）
- `--mock`: API キーの有無にかかわらず強制的に Mock モードで実行

---

## レポートの見方と終了コード

実行完了後、`<out>` ディレクトリに以下の 2 ファイルが出力されます。

1. **`dcf_eval_report.json`**: メタ情報（SUT/Judge モデル、ルーブリック版数・短縮 SHA-256、実行日時、モック有無）、ケース別の決定的チェック結果（D1〜D8）、レンジ乖離幅、Judge スコア・採点理由・`critical_flags`、スイート集計と絶対ゲート判定結果の全詳細。
2. **`dcf_eval_report.md`**: 上記 JSON の人間向けサマリー表（GitHub Actions の `$GITHUB_STEP_SUMMARY` にもそのまま出力されます）。

### 絶対ゲート条件（MVP）

以下をすべて満たす場合のみ **PASS** となります。

- 決定的チェック（D1〜D5、D7 の単一ケース 5%pt 超逸脱、D8 の空文字/日本語欠如）の **ハード失敗が 0 件**
- ゴールデンレンジ適合率（D7）が **80% 以上**（かつ単一ケースでレンジ端から **5%pt 超の逸脱がないこと**）
- Judge 3 軸（`growth_plausibility`, `financial_consistency`, `reasoning_quality`）の **各軸平均が 3.5 / 5.0 以上**
- 重要軸 `financial_consistency` の **最低点（min）が 3 以上**（単一ケースでも `<= 2` があると Fail）

### 終了コード

| 終了コード | 意味 |
|---|---|
| `0` | 絶対ゲート PASS（または Mock モード完走） |
| `1` | 絶対ゲート FAIL（決定的チェックハード失敗、レンジ適合率未達、または Judge スコア未達） |
| `2` | インフラエラー（ファイル読込失敗、CLI 引数不正、全ケースで Judge 呼び出し/パース失敗 等） |

---

## ゴールデンケースの作成・レビュー・更新手順

1. **スナップショット固定原則**: 評価実行時に Yahoo Finance / FMP 等の外部財務 API は呼びません。特定時点の財務データ（`StockFinancials`）とニュース（`Vec<StockNewsItem>`）を JSONL 1 行として固定し、`as_of_date` を記録します。
2. **開発者レビュー必須**: LLM の出力をそのまま期待値（`expected`）にコピーしないでください。開発者本人が財務数値・逆算 DCF・ニュースを確認したうえで以下を確定します。
   - `growth_rate_base_range`, `growth_rate_bull_range`, `growth_rate_bear_range`, `min_spread`
   - `required_reasoning_points`（根拠レポートに含めるべき要点）
   - `forbidden_claims`（含めてはいけない誤認・禁止表現）
3. **レビュー署名**: 確認完了後、該当行の `"draft": false`、`"reviewer": "<GitHubハンドル等>"`、`"reviewed_at": "YYYY-MM-DD"` に更新してください。
4. **更新・版数ルール**: 既存ケースの期待レンジを大きく変更する場合は、時系列比較の整合性を保つためファイル版数（`dcf_v1.jsonl` → `dcf_v2.jsonl`）を上げます。

---

## 後続 PR へ先送りしている機能（MVP スコープ外）

- 週次 `schedule` トリガーの有効化（現在は `workflow_dispatch` 手動実行のみ）
- Fail / Regression 時の GitHub Issue 自動起票・既存 Issue へのコメント追記
- ベースラインファイル（`evals/baselines/dcf_baseline.json`）との自動比較（`-0.4` 点回帰ゲート・ルーブリック SHA-256 不一致ガード）
- 条件付き 2 段階再試行（`N=1` → 異常候補のみ `N=3` 中央値判定）
- ニュース要約（`summarize_news`）の評価スイート（Phase 2）
- DCF ゴールデンセットの 6 件 → 12 件への拡充
