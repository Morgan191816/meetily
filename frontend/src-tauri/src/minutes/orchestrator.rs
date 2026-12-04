//! 会议纪要编排 — 移植自 `meeting_transcribe/assistant_bridge.py:583-725`。
//!
//! 顺序：术语纠正 → step2 → step3 → 冲突 → 参会人 → 溯源 → 质检 → 渲染 05/07 → Excel。
//! LLM 通过 `MinutesLlm` 注入（生产走统一模型配置，测试走 stub，不访问网络）。
//!
//! 与 Python 的差异（已裁定）：prompt 喂纠错后文本；日期先归一化再落 frontmatter。

use chrono::NaiveDate;
use tokio_util::sync::CancellationToken;

use crate::audio::transcription::term_correction::correct_terms;
use crate::minutes::conflict::detect_conflicts;
use crate::minutes::dates::parse_date;
use crate::minutes::excel::build_workbook_bytes;
use crate::minutes::llm::{merge_usage, KnowledgePoint, MinutesDraft, QuizItem, TaskItem};
use crate::minutes::names::extract_attendees;
use crate::minutes::quality::render_quality_report;
use crate::minutes::render::{render_minutes, MinutesRenderInput};
use crate::minutes::templates::{self, MinutesTemplate};
use crate::minutes::traceability::{verify_claims, ClaimKind, ClaimResult, Verdict};
use crate::minutes::validate::validate_tasks;

/// 两次 LLM 调用；测试注入 stub，生产注入 reqwest 实现。
#[async_trait::async_trait]
pub trait MinutesLlm: Send + Sync {
    async fn summarize(
        &self,
        corrected_text: &str,
        template: &MinutesTemplate,
    ) -> Result<(MinutesDraft, Option<(u32, u32)>), String>;
    async fn extract_tasks(
        &self,
        corrected_text: &str,
    ) -> Result<(Vec<TaskItem>, Option<(u32, u32)>), String>;
    /// 仅培训模板调用；默认空实现让测试 stub 无需关心。
    async fn extract_quiz(
        &self,
        _knowledge_points: &[KnowledgePoint],
        _corrected_text: &str,
    ) -> Result<Vec<QuizItem>, String> {
        Ok(Vec::new())
    }
}

/// 编排产物；`tasks` 为质检修复后的任务，用于落库与 Excel 导出。
#[derive(Debug)]
pub struct MinutesOutput {
    pub title: String,
    pub meeting_date: String,
    pub minutes_markdown: String,
    pub quality_markdown: String,
    pub excel_bytes: Vec<u8>,
    pub tasks: Vec<TaskItem>,
    pub traceability_pass: bool,
    pub validation_pass: bool,
    /// step2 + step3 的累计用量（输入、输出）。
    pub usage: Option<(u32, u32)>,
}

/// 阶段进度回调：`(stage, percent)`。命令层桥接成 Tauri 事件，测试传空实现。
pub type ProgressSink<'a> = &'a (dyn Fn(&str, u32) + Sync);

/// 编排输入。`title_hint` / `project` / `source` / `metadata_created_at` 由命令层提供，
/// 测试可全部省略（brief 的 `run_minutes` 签名）。
pub struct MinutesInput<'a> {
    pub text: &'a str,
    pub members: &'a [String],
    pub today: NaiveDate,
    pub title_hint: Option<&'a str>,
    pub project: Option<&'a str>,
    pub source: Option<&'a str>,
    /// metadata.json 的 created_at（RFC3339），对应 Python `_fallback_date`。
    pub metadata_created_at: Option<&'a str>,
    /// 会议类型模板 id；缺省或未知时回退 `templates::DEFAULT_ID`。
    pub template_id: Option<&'a str>,
    pub cancel: Option<&'a CancellationToken>,
}

/// brief 的固定签名：不注入标题/项目/元数据，日期回退到 `today`。
pub async fn run_minutes(
    text: &str,
    llm: &dyn MinutesLlm,
    members: &[String],
    today: NaiveDate,
) -> Result<MinutesOutput, String> {
    run_minutes_with(
        MinutesInput {
            text,
            members,
            today,
            title_hint: None,
            project: None,
            source: None,
            metadata_created_at: None,
            template_id: None,
            cancel: None,
        },
        llm,
    )
    .await
}

pub async fn run_minutes_with(
    input: MinutesInput<'_>,
    llm: &dyn MinutesLlm,
) -> Result<MinutesOutput, String> {
    run_minutes_with_progress(input, llm, &|_, _| {}).await
}

/// 同 `run_minutes_with`，额外在每个阶段边界回调进度。
///
/// `done` 不在这里发出：命令层要等纪要落库后才能报完成，否则前端收到 `done`
/// 立刻回读会拿到旧数据。
pub async fn run_minutes_with_progress(
    input: MinutesInput<'_>,
    llm: &dyn MinutesLlm,
    progress: ProgressSink<'_>,
) -> Result<MinutesOutput, String> {
    // 1. 术语纠正（单趟最长匹配；未初始化时原样返回）
    progress("correcting", 5);
    let corrected = correct_terms(input.text);
    ensure_not_cancelled(input.cancel)?;

    // 2. step2 总结（模板决定提示词与后续渲染顺序）
    let template = templates::find(input.template_id.unwrap_or(templates::DEFAULT_ID));
    progress("summarizing", 25);
    let (mut draft, step2_usage) = llm
        .summarize(&corrected, template)
        .await
        .map_err(|error| format!("纪要生成失败：{error}"))?;
    ensure_not_cancelled(input.cancel)?;

    // 2.5 培训模板：自测题单独生成；失败只告警，主纪要照常产出
    if template.id == templates::TRAINING_ID {
        match llm.extract_quiz(&draft.knowledge_points, &corrected).await {
            Ok(quiz) => draft.quiz = quiz,
            Err(error) => log::warn!("自测题生成失败，已跳过：{error}"),
        }
        ensure_not_cancelled(input.cancel)?;
    }

    // 3. step3 任务拆解
    progress("extracting", 55);
    let (tasks, step3_usage) = llm
        .extract_tasks(&corrected)
        .await
        .map_err(|error| format!("行动项提取失败：{error}"))?;
    let usage = merge_usage(step2_usage, step3_usage);
    ensure_not_cancelled(input.cancel)?;

    // 4. 冲突检测（对原始任务，与 Python `_step35` 一致）
    let conflicts = detect_conflicts(&tasks);

    // 5. 参会人：先看「参会人员：」行，无则回退到说话人标签。
    // 当前命令层喂的是 `[MM:SS] text`（无 `### 姓名` 头，应用无 diarization、`speaker`
    // 列无写入方），所以说话人回退在应用路径上不可达，仅保留 Python 桥接的库级兼容。
    let (mut attendees, mut unmatched_attendees) = extract_attendees(&corrected, input.members);
    if attendees.is_empty() {
        let labels = speaker_labels(&corrected);
        if !labels.is_empty() {
            attendees = labels
                .iter()
                .filter(|name| input.members.iter().any(|member| member == *name))
                .cloned()
                .collect();
            unmatched_attendees = labels
                .into_iter()
                .filter(|name| !input.members.iter().any(|member| member == name))
                .collect();
        }
    }

    // 6. 溯源：按 kind 三次调用后合并（决策 → 风险 → 任务），不含议题标题
    progress("tracing", 70);
    let claims = build_claims(&draft, &tasks, &corrected);
    let traceability_pass = claims
        .iter()
        .all(|claim| !matches!(claim.verdict, Verdict::Unsupported));
    ensure_not_cancelled(input.cancel)?;

    // 7. 质检（自动修复 + 校验）
    progress("validating", 80);
    let validation = validate_tasks(&tasks, input.members, input.today);

    // 8. 渲染 05 / 07
    progress("rendering", 90);
    let hint = input
        .title_hint
        .map(str::trim)
        .filter(|title| !title.is_empty());
    // 导入录音的标题是「20261114094312-文件名」，当纪要标题太丑，改用模型拟的标题
    let title = match hint {
        Some(hint) if date_from_title(hint).is_none() => hint.to_string(),
        _ => {
            let draft_title = draft.title.trim();
            if !draft_title.is_empty() {
                draft_title.to_string()
            } else {
                hint.unwrap_or("会议纪要").to_string()
            }
        }
    };
    let meeting_date =
        resolve_meeting_date(&draft, hint.unwrap_or(""), input.metadata_created_at, input.today);
    let minutes = render_minutes(
        &MinutesRenderInput {
            title: title.clone(),
            meeting_date: meeting_date.clone(),
            project: input.project.unwrap_or("会议").to_string(),
            source: input.source.unwrap_or("逐字稿").to_string(),
            today: input.today,
            attendees,
            unmatched_attendees,
            draft: &draft,
            validation: &validation,
            claims: &claims,
            traceability_pass,
        },
        template,
    );
    let quality_markdown = render_quality_report(&claims, &validation, &conflicts, usage);

    // 9. Excel 字节
    let excel_bytes = build_workbook_bytes(&validation.fixed_tasks, input.today)?;

    Ok(MinutesOutput {
        title,
        meeting_date,
        minutes_markdown: minutes.markdown,
        quality_markdown,
        excel_bytes,
        tasks: validation.fixed_tasks,
        traceability_pass,
        validation_pass: validation.pass,
        usage,
    })
}

/// S1：决策内容 → 风险描述 → 任务名 → 知识点 → 问答，各自单 kind 校验后按顺序合并。
///
/// 合并后再按 verdict 稳定分组（verified → inferred → unsupported，组内保持原序）：
/// Python `_build_claim_map` 先拼三组再逐条赋 map，同文本跨类时后写覆盖。
fn build_claims(draft: &MinutesDraft, tasks: &[TaskItem], source: &str) -> Vec<ClaimResult> {
    let decisions: Vec<String> = draft
        .decisions
        .iter()
        .map(|decision| decision.content.clone())
        .collect();
    let risks: Vec<String> = draft
        .risks
        .iter()
        .map(|risk| risk.description.clone())
        .collect();
    // 不 trim：渲染侧用未 trim 的任务名查 map，trim 会导致带首尾空格的声明丢标记
    let task_names: Vec<String> = tasks
        .iter()
        .map(|task| task.task_name.clone())
        .filter(|name| !name.is_empty())
        .collect();

    let knowledge: Vec<String> = draft
        .knowledge_points
        .iter()
        .filter(|point| !point.title.is_empty())
        .map(|point| point.claim_text())
        .collect();
    let qa_answers: Vec<String> = draft
        .qa
        .iter()
        .map(|pair| pair.answer.clone())
        .filter(|answer| !answer.is_empty())
        .collect();

    let mut claims = verify_claims(&decisions, source, ClaimKind::Decision);
    claims.extend(verify_claims(&risks, source, ClaimKind::Risk));
    claims.extend(verify_claims(&task_names, source, ClaimKind::Task));
    claims.extend(verify_claims(&knowledge, source, ClaimKind::Knowledge));
    claims.extend(verify_claims(&qa_answers, source, ClaimKind::Qa));
    claims.sort_by_key(|claim| match claim.verdict {
        Verdict::Verified => 0,
        Verdict::Inferred => 1,
        Verdict::Unsupported => 2,
    });
    claims
}

/// 标题/文件夹名开头的 `YYYYMMDD`：导入的录音以录制时间命名（`20261114094312-…`），
/// 这是唯一可靠的会议日期；`created_at` 是导入时间，模型猜的 `draft.date` 更不可信。
fn date_from_title(title: &str) -> Option<NaiveDate> {
    let digits: String = title.chars().take_while(char::is_ascii_digit).collect();
    if digits.len() < 8 {
        return None;
    }
    NaiveDate::from_ymd_opt(
        digits[0..4].parse().ok()?,
        digits[4..6].parse().ok()?,
        digits[6..8].parse().ok()?,
    )
}

/// S2：标题录制时间戳 → metadata.created_at[:10] → draft.date → today；可解析时归一化为 YYYY-MM-DD。
fn resolve_meeting_date(
    draft: &MinutesDraft,
    title: &str,
    metadata_created_at: Option<&str>,
    today: NaiveDate,
) -> String {
    if let Some(date) = date_from_title(title) {
        return date.format("%Y-%m-%d").to_string();
    }

    let raw = metadata_created_at
        .map(str::trim)
        .filter(|created| !created.is_empty())
        .map(|created| created.chars().take(10).collect::<String>())
        .unwrap_or_else(|| draft.date.trim().to_string());
    if raw.is_empty() {
        return today.format("%Y-%m-%d").to_string();
    }

    parse_date(&raw, today)
        .map(|date| date.format("%Y-%m-%d").to_string())
        .unwrap_or(raw)
}

/// 说话人标签：`### 张三 [00:01]` → 张三；跳过 SPEAKER_xx（照 `_extract_speaker_names`）。
/// 保留首次出现顺序（Python 用 list，不排序）。
fn speaker_labels(text: &str) -> Vec<String> {
    let mut labels: Vec<String> = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("### ") else {
            continue;
        };
        let label = rest.split('[').next().unwrap_or("").trim();
        if !label.is_empty()
            && !label.starts_with("SPEAKER_")
            && !labels.iter().any(|existing| existing == label)
        {
            labels.push(label.to_string());
        }
    }
    labels
}

fn ensure_not_cancelled(cancel: Option<&CancellationToken>) -> Result<(), String> {
    match cancel {
        Some(token) if token.is_cancelled() => Err("纪要生成已取消".to_string()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::minutes::llm::{Decision, KnowledgePoint, QaPair, Risk};

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 8, 4).unwrap()
    }

    fn members() -> Vec<String> {
        vec!["许日政".to_string(), "杨朋".to_string()]
    }

    fn step2_fixture() -> MinutesDraft {
        MinutesDraft {
            title: "路灯会议".to_string(),
            date: "2026-08-04".to_string(),
            decisions: vec![Decision {
                content: "华硕不落总灯已经结案".to_string(),
                basis: "会上确认".to_string(),
                effective_date: "2026-08-04".to_string(),
            }],
            ..Default::default()
        }
    }

    fn step3_fixture() -> Vec<TaskItem> {
        vec![TaskItem {
            task_name: "跟进冯亚项目进度".to_string(),
            owner: "许日政".to_string(),
            participants: "杨朋".to_string(),
            deadline: "2026-08-07".to_string(),
            ..Default::default()
        }]
    }

    struct StubLlm {
        draft: MinutesDraft,
        tasks: Vec<TaskItem>,
    }

    impl StubLlm {
        fn new(draft: MinutesDraft, tasks: Vec<TaskItem>) -> Self {
            Self { draft, tasks }
        }
    }

    #[async_trait::async_trait]
    impl MinutesLlm for StubLlm {
        async fn summarize(
            &self,
            _corrected_text: &str,
            _template: &MinutesTemplate,
        ) -> Result<(MinutesDraft, Option<(u32, u32)>), String> {
            Ok((self.draft.clone(), None))
        }

        async fn extract_tasks(
            &self,
            _corrected_text: &str,
        ) -> Result<(Vec<TaskItem>, Option<(u32, u32)>), String> {
            Ok((self.tasks.clone(), None))
        }
    }

    /// 两步都返回用量，验证编排层累加。
    struct UsageLlm;

    #[async_trait::async_trait]
    impl MinutesLlm for UsageLlm {
        async fn summarize(
            &self,
            _corrected_text: &str,
            _template: &MinutesTemplate,
        ) -> Result<(MinutesDraft, Option<(u32, u32)>), String> {
            Ok((step2_fixture(), Some((10, 20))))
        }

        async fn extract_tasks(
            &self,
            _corrected_text: &str,
        ) -> Result<(Vec<TaskItem>, Option<(u32, u32)>), String> {
            Ok((step3_fixture(), Some((30, 40))))
        }
    }

    struct FailingLlm;

    #[async_trait::async_trait]
    impl MinutesLlm for FailingLlm {
        async fn summarize(
            &self,
            _corrected_text: &str,
            _template: &MinutesTemplate,
        ) -> Result<(MinutesDraft, Option<(u32, u32)>), String> {
            Err("模型不可用".to_string())
        }

        async fn extract_tasks(
            &self,
            _corrected_text: &str,
        ) -> Result<(Vec<TaskItem>, Option<(u32, u32)>), String> {
            Err("模型不可用".to_string())
        }
    }

    /// 记录自测题调用次数；结果由用例指定（成功或失败）。
    struct QuizLlm {
        calls: std::sync::atomic::AtomicUsize,
        result: Result<Vec<QuizItem>, String>,
    }

    impl QuizLlm {
        fn new(result: Result<Vec<QuizItem>, String>) -> Self {
            Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
                result,
            }
        }
    }

    #[async_trait::async_trait]
    impl MinutesLlm for QuizLlm {
        async fn summarize(
            &self,
            _corrected_text: &str,
            _template: &MinutesTemplate,
        ) -> Result<(MinutesDraft, Option<(u32, u32)>), String> {
            Ok((step2_fixture(), None))
        }

        async fn extract_tasks(
            &self,
            _corrected_text: &str,
        ) -> Result<(Vec<TaskItem>, Option<(u32, u32)>), String> {
            Ok((step3_fixture(), None))
        }

        async fn extract_quiz(
            &self,
            _knowledge_points: &[KnowledgePoint],
            _corrected_text: &str,
        ) -> Result<Vec<QuizItem>, String> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.result.clone()
        }
    }

    fn quiz_fixture() -> Vec<QuizItem> {
        vec![QuizItem {
            question: "梯度方向是？".to_string(),
            answer: "负梯度".to_string(),
            explanation: "沿下降最快方向".to_string(),
        }]
    }

    async fn run_with_template(template_id: &str, llm: &QuizLlm) -> MinutesOutput {
        run_minutes_with(
            MinutesInput {
                text: "参会人员：许日政\n会上确认华硕不落总灯已经结案。跟进冯亚项目进度。",
                members: &members(),
                today: today(),
                title_hint: None,
                project: None,
                source: None,
                metadata_created_at: None,
                template_id: Some(template_id),
                cancel: None,
            },
            llm,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn training_template_generates_and_renders_quiz() {
        let llm = QuizLlm::new(Ok(quiz_fixture()));
        let out = run_with_template("training", &llm).await;
        assert_eq!(llm.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(out.minutes_markdown.contains("## 自测题"));
        assert!(out.minutes_markdown.contains("梯度方向是？"));
        assert!(out.minutes_markdown.contains("<summary>答案</summary>"));
    }

    #[tokio::test]
    async fn non_training_template_does_not_generate_quiz() {
        let llm = QuizLlm::new(Ok(quiz_fixture()));
        let out = run_with_template("general", &llm).await;
        assert_eq!(llm.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!out.minutes_markdown.contains("## 自测题"));
    }

    #[tokio::test]
    async fn quiz_failure_keeps_main_minutes() {
        let llm = QuizLlm::new(Err("模型不可用".to_string()));
        let out = run_with_template("training", &llm).await;
        assert_eq!(llm.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!out.minutes_markdown.contains("## 自测题"));
        assert!(out.minutes_markdown.contains("## 核心结论"));
    }

    #[tokio::test]
    async fn raw_recording_title_falls_back_to_draft_title() {
        let stub = StubLlm::new(step2_fixture(), step3_fixture());
        let roster = members();
        // 导入录音的标题是录制时间戳+文件名，改用模型拟的标题；日期仍取录制时间戳
        let raw = run_minutes_with(
            MinutesInput {
                text: "参会人员：许日政\n会上确认华硕不落总灯已经结案。",
                members: &roster,
                today: today(),
                title_hint: Some("20261114094312-开关电源基础理论与设计培训-音频-1"),
                project: None,
                source: None,
                metadata_created_at: None,
                template_id: None,
                cancel: None,
            },
            &stub,
        )
        .await
        .unwrap();
        assert_eq!(raw.title, "路灯会议");
        assert_eq!(raw.meeting_date, "2026-11-14");

        // 用户自己起的标题优先保留
        let named = run_minutes_with(
            MinutesInput {
                text: "参会人员：许日政\n会上确认华硕不落总灯已经结案。",
                members: &roster,
                today: today(),
                title_hint: Some("周会"),
                project: None,
                source: None,
                metadata_created_at: None,
                template_id: None,
                cancel: None,
            },
            &stub,
        )
        .await
        .unwrap();
        assert_eq!(named.title, "周会");
    }

    #[tokio::test]
    async fn orchestrator_produces_all_three_outputs() {
        let stub = StubLlm::new(step2_fixture(), step3_fixture());
        let out = run_minutes(
            "参会人员：许日政\n会上确认华硕不落总灯已经结案。跟进冯亚项目进度。",
            &stub,
            &members(),
            today(),
        )
        .await
        .unwrap();
        assert!(out.minutes_markdown.contains("## 决策事项"));
        assert!(out.quality_markdown.contains("## 溯源校验"));
        assert!(!out.excel_bytes.is_empty());
        assert_eq!(out.title, "路灯会议");
        assert_eq!(out.meeting_date, "2026-08-04");
        assert_eq!(out.tasks.len(), 1);
    }

    #[tokio::test]
    async fn usage_accumulates_across_steps() {
        let out = run_minutes(
            "参会人员：许日政\n会上确认华硕不落总灯已经结案。跟进冯亚项目进度。",
            &UsageLlm,
            &members(),
            today(),
        )
        .await
        .unwrap();
        assert_eq!(out.usage, Some((40, 60)));
        assert!(out.quality_markdown.contains("- 模型用量：输入 40 tokens / 输出 60 tokens"));
    }

    #[tokio::test]
    async fn llm_failure_keeps_error_readable() {
        let err = run_minutes("原文", &FailingLlm, &[], today())
            .await
            .unwrap_err();
        assert!(err.contains("纪要生成失败"));
    }

    #[tokio::test]
    async fn progress_sink_reports_stage_boundaries() {
        let stub = StubLlm::new(step2_fixture(), step3_fixture());
        let stages = std::sync::Mutex::new(Vec::new());
        let sink = |stage: &str, percent: u32| {
            stages.lock().unwrap().push((stage.to_string(), percent));
        };
        run_minutes_with_progress(
            MinutesInput {
                text: "参会人员：许日政\n会上确认华硕不落总灯已经结案。跟进冯亚项目进度。",
                members: &members(),
                today: today(),
                title_hint: None,
                project: None,
                source: None,
                metadata_created_at: None,
                template_id: None,
                cancel: None,
            },
            &stub,
            &sink,
        )
        .await
        .unwrap();

        let stages = stages.lock().unwrap();
        let names: Vec<&str> = stages.iter().map(|(stage, _)| stage.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "correcting",
                "summarizing",
                "extracting",
                "tracing",
                "validating",
                "rendering"
            ]
        );
        assert!(
            stages.windows(2).all(|pair| pair[0].1 < pair[1].1),
            "百分比应递增"
        );
    }

    #[tokio::test]
    async fn cancelled_run_stops_before_llm() {
        let token = CancellationToken::new();
        token.cancel();
        let err = run_minutes_with(
            MinutesInput {
                text: "原文",
                members: &[],
                today: today(),
                title_hint: None,
                project: None,
                source: None,
                metadata_created_at: None,
                template_id: None,
                cancel: Some(&token),
            },
            &StubLlm::new(step2_fixture(), step3_fixture()),
        )
        .await
        .unwrap_err();
        assert!(err.contains("已取消"));
    }

    #[test]
    fn claims_merge_decisions_risks_tasks_without_topics() {
        let draft = MinutesDraft {
            decisions: vec![Decision {
                content: "华硕不落总灯已经结案".to_string(),
                ..Default::default()
            }],
            topics: vec![crate::minutes::llm::Topic {
                title: "议题标题不应参与溯源".to_string(),
                ..Default::default()
            }],
            risks: vec![crate::minutes::llm::Risk {
                description: "预算还没批".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let claims = build_claims(&draft, &step3_fixture(), "华硕不落总灯已经结案。预算还没批。跟进冯亚项目进度。");
        let kinds: Vec<ClaimKind> = claims.iter().map(|claim| claim.kind).collect();
        assert_eq!(
            kinds,
            vec![ClaimKind::Decision, ClaimKind::Risk, ClaimKind::Task]
        );
        assert!(!claims.iter().any(|claim| claim.claim.contains("议题标题")));
    }

    /// 同文本跨类、verdict 不同：Python 先写 verified 组再写 inferred 组，
    /// 同文本后者覆盖，最终标记必须与 Python 一致（推论），不能被任务/风险类别反超。
    #[test]
    fn duplicate_claim_text_across_kinds_uses_verdict_group_order() {
        let source = "预算还在审批，采购部说要再等等，具体时间没定。";
        let draft = MinutesDraft {
            decisions: vec![Decision {
                content: "预算审批".to_string(),
                ..Default::default()
            }],
            risks: vec![Risk {
                description: "预算审批".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let claims = build_claims(&draft, &[], source);
        let duplicates: Vec<&ClaimResult> = claims
            .iter()
            .filter(|claim| claim.claim == "预算审批")
            .collect();
        assert_eq!(duplicates.len(), 2, "决策与风险各产生一条同文本声明");
        assert_eq!(duplicates[0].kind, ClaimKind::Risk);
        assert_eq!(duplicates[0].verdict, Verdict::Verified);
        assert_eq!(duplicates[1].kind, ClaimKind::Decision);
        assert_eq!(duplicates[1].verdict, Verdict::Inferred);

        // 最终标记：map 后写覆盖 → 两处都是〔推论〕
        let validation = crate::minutes::validate::ValidationOutcome::default();
        let minutes = render_minutes(
            &MinutesRenderInput {
                title: "标题".to_string(),
                meeting_date: "2026-08-04".to_string(),
                project: "会议".to_string(),
                source: "逐字稿".to_string(),
                today: today(),
                attendees: Vec::new(),
                unmatched_attendees: Vec::new(),
                draft: &draft,
                validation: &validation,
                claims: &claims,
                traceability_pass: true,
            },
            templates::find(templates::DEFAULT_ID),
        );
        assert!(
            minutes.markdown.contains("- 决策-01：预算审批〔推论〕"),
            "决策行标记应为〔推论〕\n{}",
            minutes.markdown
        );
        assert!(minutes.markdown.contains("- 预算审批〔推论〕"));
    }

    #[test]
    fn claims_include_knowledge_and_qa() {
        let draft = MinutesDraft {
            knowledge_points: vec![KnowledgePoint {
                title: "梯度下降".to_string(),
                definition: "沿负梯度方向迭代".to_string(),
                ..Default::default()
            }],
            qa: vec![QaPair {
                question: "学习率太大怎么办？".to_string(),
                answer: "减小学习率".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let source = "我们沿负梯度方向迭代。讲师说：减小学习率。";
        let claims = build_claims(&draft, &[], source);

        let knowledge = claims
            .iter()
            .find(|claim| claim.kind == ClaimKind::Knowledge)
            .expect("应包含知识点声明");
        assert_eq!(knowledge.claim, "梯度下降：沿负梯度方向迭代");
        assert_eq!(knowledge.verdict, Verdict::Verified);

        let qa = claims
            .iter()
            .find(|claim| claim.kind == ClaimKind::Qa)
            .expect("应包含问答声明");
        assert_eq!(qa.claim, "减小学习率");
        assert_eq!(qa.verdict, Verdict::Verified);
    }

    #[test]
    fn knowledge_claim_without_source_match_is_unsupported() {
        let draft = MinutesDraft {
            knowledge_points: vec![KnowledgePoint {
                title: "梯度下降".to_string(),
                definition: "沿负梯度方向迭代".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let claims = build_claims(&draft, &[], "今天天气很好，我们开始上课。");
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].verdict, Verdict::Unsupported);
    }

    #[test]
    fn meeting_date_prefers_title_timestamp_then_metadata_then_today() {
        let empty = MinutesDraft::default();
        // 导入的录音标题带录制时间，优先于导入时间（created_at）与模型猜的日期
        assert_eq!(
            resolve_meeting_date(
                &empty,
                "20261114094312-开关电源基础理论与设计培训-音频-1",
                Some("2026-11-27T01:52:05+00:00"),
                today()
            ),
            "2026-11-14"
        );
        assert_eq!(
            resolve_meeting_date(&empty, "", Some("2026-08-03T10:00:00+08:00"), today()),
            "2026-08-03"
        );
        assert_eq!(resolve_meeting_date(&empty, "会议纪要", None, today()), "2026-08-04");

        let relative = MinutesDraft {
            date: "下周三".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_meeting_date(&relative, "", None, today()),
            "2026-08-12"
        );
    }

    #[test]
    fn speaker_labels_skip_anonymous_speakers() {
        let labels = speaker_labels("### 张三 [00:01]\n内容\n### SPEAKER_00 [00:02]\n内容");
        assert_eq!(labels, vec!["张三"]);
    }
}
