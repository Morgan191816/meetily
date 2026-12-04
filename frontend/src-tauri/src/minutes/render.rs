//! 05 会议纪要渲染 — 移植自 `meeting_transcribe/assistant_bridge.py:331-540`。
//!
//! 12 个区块的顺序与文案逐行对照 Python。Python 里「rich 为空时回退 ctx 扁平字段」
//! 的分支不可达（扁平字段由同一 rich 派生），不移植。

use std::collections::HashMap;

use chrono::NaiveDate;

use crate::minutes::dates::parse_date;
use crate::minutes::llm::MinutesDraft;
use crate::minutes::templates::{MinutesTemplate, Section};
use crate::minutes::traceability::{ClaimResult, Confidence, Verdict};
use crate::minutes::validate::ValidationOutcome;

pub struct MinutesDocument {
    pub markdown: String,
}

/// 渲染所需的全部上下文；`draft` 为 step2 富结构，`validation` 携带修复后的任务与
/// 自检结论，`claims` 为桥接层重跑的溯源结果（照 `_build_claim_map` 的声明集合）。
pub struct MinutesRenderInput<'a> {
    pub title: String,
    pub meeting_date: String,
    /// 输出目录名（Python `output_dir.name`）。
    pub project: String,
    pub source: String,
    /// 注入的参考日，用于下次会议日期归一化。
    pub today: NaiveDate,
    pub attendees: Vec<String>,
    pub unmatched_attendees: Vec<String>,
    pub draft: &'a MinutesDraft,
    pub validation: &'a ValidationOutcome,
    pub claims: &'a [ClaimResult],
    pub traceability_pass: bool,
}

pub fn render_minutes(
    input: &MinutesRenderInput<'_>,
    template: &MinutesTemplate,
) -> MinutesDocument {
    let draft = input.draft;
    let fixed = &input.validation.fixed_tasks;
    let claim_map = build_claim_map(input.claims);
    let mut lines: Vec<String> = Vec::new();

    // ── 1. YAML frontmatter（Obsidian 属性，Dataview 可查询） ──
    lines.push("---".to_string());
    lines.push("type: meeting".to_string());
    lines.push(format!("title: {}", yaml_quote(&input.title)));
    lines.push(format!("date: {}", input.meeting_date));
    lines.push(format!("project: {}", yaml_quote(&input.project)));
    lines.push(format!("attendees: [{}]", input.attendees.join(", ")));
    lines.push(format!("action_items: {}", fixed.len()));
    // TaskItem 没有状态字段，全部按 Python 的默认「未开始」计，未完成数即总数
    lines.push(format!("open_action_items: {}", fixed.len()));
    lines.push(format!("source: {}", yaml_quote(&input.source)));
    lines.push("---".to_string());
    lines.push(String::new());

    // ── 2. 标题块（标题 + 日期 + 参会人员 + 待确认人员） ──
    lines.push(format!("# 会议纪要：{}", input.title));
    lines.push(format!("日期：{}", input.meeting_date));
    if !input.attendees.is_empty() {
        lines.push(format!("参会人员：{}", input.attendees.join(",")));
    }
    if !input.unmatched_attendees.is_empty() {
        lines.push(format!(
            "待确认人员：{}",
            input.unmatched_attendees.join(",")
        ));
    }
    lines.push(String::new());

    // ── 3. 按模板章节顺序输出（核心结论随摘要输出，保持结论先行） ──
    for section in template.sections {
        match section {
            Section::Overview => {
                if !draft.overview.is_empty() {
                    lines.push("## 会议摘要".to_string());
                    lines.push(draft.overview.clone());
                    lines.push(String::new());
                }

                let mut core: Vec<&str> = draft
                    .decisions
                    .iter()
                    .map(|d| d.content.as_str())
                    .filter(|content| !content.is_empty())
                    .take(3)
                    .collect();
                if core.len() < 3 {
                    for topic in &draft.topics {
                        if !topic.conclusion.is_empty()
                            && !core.contains(&topic.conclusion.as_str())
                        {
                            core.push(&topic.conclusion);
                        }
                        if core.len() >= 3 {
                            break;
                        }
                    }
                }
                if !core.is_empty() {
                    lines.push("## 核心结论".to_string());
                    for content in &core {
                        lines.push(format!("- {content}"));
                    }
                    lines.push(String::new());
                }
            }
            Section::Custom => {
                // 按模板声明顺序展开；内容缺失的章节直接跳过，不输出空标题
                for spec in template.custom_sections {
                    if template.id == crate::minutes::templates::TRAINING_ID {
                        // 培训模板的章节来自专用数组，而不是模型自由发挥的 custom_sections
                        render_training_section(&mut lines, spec.heading, draft, &claim_map);
                    } else if let Some(custom) = draft
                        .custom_sections
                        .iter()
                        .find(|custom| custom.heading == spec.heading)
                    {
                        lines.push(format!("## {}", custom.heading));
                        lines.push(custom.markdown.clone());
                        lines.push(String::new());
                    }
                }
            }
            Section::Topics => {
                lines.push("## 会议议题".to_string());
                if !draft.topics.is_empty() {
                    for (offset, topic) in draft.topics.iter().enumerate() {
                        let index = offset + 1;
                        let title = if topic.title.is_empty() {
                            format!("议题 {index}")
                        } else {
                            topic.title.clone()
                        };
                        lines.push(format!("{index}. {title}"));
                        for (label, value) in [
                            ("讨论要点", &topic.discussion),
                            ("结论", &topic.conclusion),
                            ("分歧点", &topic.disagreement),
                        ] {
                            if !value.is_empty() {
                                lines.push(format!("   - {label}：{value}"));
                            }
                        }
                    }
                } else {
                    lines.push("（未提取到明确议题）".to_string());
                }
                lines.push(String::new());
            }
            Section::Decisions => {
                lines.push("## 决策事项".to_string());
                if !draft.decisions.is_empty() {
                    for (offset, decision) in draft.decisions.iter().enumerate() {
                        let content = strip_inference_marker(&decision.content);
                        let marker = verdict_marker(claim_map.get(content).copied());
                        let mut detail = Vec::new();
                        if !decision.basis.is_empty() {
                            detail.push(format!("依据：{}", decision.basis));
                        }
                        if !decision.effective_date.is_empty() {
                            detail.push(format!("生效：{}", decision.effective_date));
                        }
                        let suffix = if detail.is_empty() {
                            String::new()
                        } else {
                            format!("（{}）", detail.join("；"))
                        };
                        lines.push(format!(
                            "- 决策-{:02}：{content}{marker}{suffix}",
                            offset + 1
                        ));
                    }
                } else {
                    lines.push("本次会议无明确决策事项。".to_string());
                }
                lines.push(String::new());
            }
            Section::Actions => {
                lines.push("## 行动项".to_string());
                if !fixed.is_empty() {
                    lines.push(
                        "| 序号 | 任务名称 | 责任人 | 参与人 | 截止日期 | 状态 |".to_string(),
                    );
                    lines.push(
                        "|------|----------|--------|--------|----------|------|".to_string(),
                    );
                    for (offset, task) in fixed.iter().enumerate() {
                        let name = strip_inference_marker(&task.task_name);
                        let marker = verdict_marker(claim_map.get(name).copied());
                        lines.push(format!(
                            "| {} | {name}{marker} | {} | {} | {} | 未开始 |",
                            offset + 1,
                            task.owner,
                            task.participants,
                            task.deadline
                        ));
                    }
                } else {
                    lines.push("本次会议未提取到行动项。".to_string());
                }
                lines.push(String::new());
            }
            Section::Risks => {
                lines.push("## 风险与阻碍".to_string());
                if !draft.risks.is_empty() {
                    for risk in &draft.risks {
                        let description = strip_inference_marker(&risk.description);
                        let marker = verdict_marker(claim_map.get(description).copied());
                        let mut detail = Vec::new();
                        if !risk.severity.is_empty() {
                            detail.push(format!("严重度：{}", risk.severity));
                        }
                        if !risk.mitigation.is_empty() {
                            detail.push(format!("缓解：{}", risk.mitigation));
                        }
                        if !risk.owner.is_empty() {
                            detail.push(format!("负责人：{}", risk.owner));
                        }
                        let suffix = if detail.is_empty() {
                            String::new()
                        } else {
                            format!("（{}）", detail.join("；"))
                        };
                        lines.push(format!("- {description}{marker}{suffix}"));
                    }
                } else {
                    lines.push("无。".to_string());
                }
                lines.push(String::new());
            }
            Section::OpenIssues => {
                if !draft.open_issues.is_empty() {
                    lines.push("## 待决问题".to_string());
                    for issue in &draft.open_issues {
                        lines.push(format!("- {issue}"));
                    }
                    lines.push(String::new());
                }
            }
            Section::NextMeeting => {
                if let Some(next) = &draft.next_meeting {
                    if !next.date.is_empty() || !next.agenda.is_empty() {
                        lines.push("## 下次会议".to_string());
                        if !next.date.is_empty() {
                            lines.push(format!(
                                "- 日期：{}",
                                normalize_meeting_date(&next.date, input.today)
                            ));
                        }
                        if !next.agenda.is_empty() {
                            lines.push(format!("- 议程：{}", next.agenda));
                        }
                        lines.push(String::new());
                    }
                }
            }
        }
    }

    // ── 12. 处理状态（透明可审计） ──
    lines.push("## 处理状态".to_string());
    lines.push(format!(
        "- 溯源校验：{}",
        if input.traceability_pass {
            "✅ 通过"
        } else {
            "⚠️ 有项需核实"
        }
    ));
    lines.push(format!(
        "- 质量自检：{}",
        if input.validation.pass {
            "✅ 通过"
        } else {
            "⚠️ 有错误项"
        }
    ));
    lines.push(String::new());

    // ── 13. 溯源出处（决策/行动项的证据，AI 纪要证据模式） ──
    let mut evidence: Vec<(&str, &str, &ClaimResult)> = Vec::new();
    for decision in &draft.decisions {
        let text = strip_inference_marker(&decision.content);
        if !text.is_empty() {
            if let Some(info) = claim_map.get(text).copied() {
                evidence.push(("决策", text, info));
            }
        }
    }
    for task in fixed {
        let name = strip_inference_marker(&task.task_name);
        if !name.is_empty() {
            if let Some(info) = claim_map.get(name).copied() {
                evidence.push(("行动项", name, info));
            }
        }
    }
    if template.id == crate::minutes::templates::TRAINING_ID {
        for point in &draft.knowledge_points {
            if point.title.is_empty() {
                continue;
            }
            let key = point.claim_text();
            if let Some(info) = claim_map.get(key.as_str()).copied() {
                evidence.push(("知识点", info.claim.as_str(), info));
            }
        }
        for pair in &draft.qa {
            if pair.answer.is_empty() {
                continue;
            }
            if let Some(info) = claim_map.get(pair.answer.as_str()).copied() {
                evidence.push(("问答", info.claim.as_str(), info));
            }
        }
    }
    if !evidence.is_empty() {
        lines.push("## 溯源出处".to_string());
        lines.push("<details>".to_string());
        lines.push("<summary>声明项的原文依据（点击查看）</summary>".to_string());
        lines.push(String::new());
        lines.push("| 类型 | 声明 | 判定 | 置信度 | 原文依据 |".to_string());
        lines.push("|------|------|------|--------|----------|".to_string());
        for (kind, text, info) in &evidence {
            // Python 只转义出处片段里的 |，声明列原样输出（保持逐字一致）
            let snippet = info
                .sources
                .first()
                .map(|source| source.chars().take(60).collect::<String>())
                .unwrap_or_default()
                .replace('|', "｜");
            lines.push(format!(
                "| {kind} | {text} | {} | {} | {snippet} |",
                verdict_label(info.verdict),
                confidence_label(info.confidence)
            ));
        }
        lines.push(String::new());
        lines.push("</details>".to_string());
        lines.push(String::new());
    }

    // ── 14. 修订记录 ──
    lines.push("<details>".to_string());
    lines.push("<summary>修订记录（点击查看）</summary>".to_string());
    lines.push(String::new());
    if !input.validation.fix_log.is_empty() {
        lines.push("| 序号 | 任务 | 修正项 |".to_string());
        lines.push("|------|------|--------|".to_string());
        for (offset, log) in input.validation.fix_log.iter().enumerate() {
            lines.push(format!(
                "| {} | {} | {} |",
                offset + 1,
                log.task_name,
                log.changes.join("; ")
            ));
        }
    } else {
        lines.push("无自动修复。".to_string());
    }
    lines.push(String::new());
    lines.push("</details>".to_string());

    MinutesDocument {
        markdown: lines.join("\n"),
    }
}

/// 培训模板的章节分发；heading 与 templates.rs 的声明一致，空内容不输出标题。
fn render_training_section(
    lines: &mut Vec<String>,
    heading: &str,
    draft: &MinutesDraft,
    claim_map: &HashMap<&str, &ClaimResult>,
) {
    match heading {
        "知识框架" => render_knowledge_framework(lines, draft),
        "知识点详解" => render_knowledge_details(lines, draft, claim_map),
        "术语表" => render_glossary(lines, draft),
        "课堂问答" => render_qa(lines, draft, claim_map),
        "自测题" => render_quiz(lines, draft),
        "课后作业" => render_assignments(lines, draft),
        _ => {}
    }
}

fn render_knowledge_framework(lines: &mut Vec<String>, draft: &MinutesDraft) {
    if draft.knowledge_points.is_empty() {
        return;
    }
    lines.push("## 知识框架".to_string());
    for (offset, point) in draft.knowledge_points.iter().enumerate() {
        lines.push(format!("{}. {}", offset + 1, point.title));
    }
    lines.push(String::new());
}

fn render_knowledge_details(
    lines: &mut Vec<String>,
    draft: &MinutesDraft,
    claim_map: &HashMap<&str, &ClaimResult>,
) {
    if draft.knowledge_points.is_empty() {
        return;
    }
    lines.push("## 知识点详解".to_string());
    for point in &draft.knowledge_points {
        let info = claim_map.get(point.claim_text().as_str()).copied();
        // 没有原文引用且原文也匹配不到 → 明确标「原文未提及」，不静默删除
        let marker = if point.quote.is_empty()
            && info.map_or(true, |result| result.verdict == Verdict::Unsupported)
        {
            "〔原文未提及〕"
        } else {
            verdict_marker(info)
        };
        lines.push(format!("### {}{}", point.title, marker));
        for (label, value) in [
            ("定义", &point.definition),
            ("原理", &point.principle),
            ("公式", &point.formula),
            ("例子", &point.example),
            ("常见误区", &point.pitfall),
        ] {
            if !value.is_empty() {
                lines.push(format!("- {label}：{value}"));
            }
        }
        if !point.quote.is_empty() {
            lines.push(format!("> 原文（可能含语音识别误差）：{}", point.quote));
        }
        lines.push(String::new());
    }
}

fn render_glossary(lines: &mut Vec<String>, draft: &MinutesDraft) {
    if draft.glossary.is_empty() {
        return;
    }
    lines.push("## 术语表".to_string());
    lines.push("| 术语 | 说明 |".to_string());
    lines.push("|------|------|".to_string());
    for entry in &draft.glossary {
        lines.push(format!("| {} | {} |", entry.term, entry.meaning));
    }
    lines.push(String::new());
}

fn render_qa(
    lines: &mut Vec<String>,
    draft: &MinutesDraft,
    claim_map: &HashMap<&str, &ClaimResult>,
) {
    if draft.qa.is_empty() {
        return;
    }
    lines.push("## 课堂问答".to_string());
    for pair in &draft.qa {
        let marker = verdict_marker(claim_map.get(pair.answer.as_str()).copied());
        lines.push(format!("**Q：** {}", pair.question));
        lines.push(format!("**A：** {}{}", pair.answer, marker));
        let meta: Vec<&str> = [pair.asker.as_str(), pair.at.as_str()]
            .into_iter()
            .filter(|value| !value.is_empty())
            .collect();
        if !meta.is_empty() {
            lines.push(format!("提问：{}", meta.join(" · ")));
        }
        lines.push(String::new());
    }
}

fn render_quiz(lines: &mut Vec<String>, draft: &MinutesDraft) {
    if draft.quiz.is_empty() {
        return;
    }
    lines.push("## 自测题".to_string());
    for (offset, item) in draft.quiz.iter().enumerate() {
        lines.push(format!("{}. {}", offset + 1, item.question));
        lines.push("<details><summary>答案</summary>".to_string());
        lines.push(String::new());
        lines.push(item.answer.clone());
        if !item.explanation.is_empty() {
            lines.push(String::new());
            lines.push(item.explanation.clone());
        }
        lines.push(String::new());
        lines.push("</details>".to_string());
        lines.push(String::new());
    }
}

fn render_assignments(lines: &mut Vec<String>, draft: &MinutesDraft) {
    if draft.assignments.is_empty() {
        return;
    }
    lines.push("## 课后作业".to_string());
    for (offset, item) in draft.assignments.iter().enumerate() {
        lines.push(format!("{}. {}", offset + 1, item));
    }
    lines.push(String::new());
}

/// 声明文本 → 溯源结果；重复文本后者覆盖（照 Python dict 赋值）。
fn build_claim_map(claims: &[ClaimResult]) -> HashMap<&str, &ClaimResult> {
    claims
        .iter()
        .map(|result| (result.claim.as_str(), result))
        .collect()
}

/// YAML 单行标量双引号转义（title/source 可能含 : , " 等）。
fn yaml_quote(text: &str) -> String {
    format!(
        "\"{}\"",
        text.replace('\\', "\\\\").replace('"', "\\\"")
    )
}

/// 去掉声明文本开头的 [推论]/〔推论〕（避免与内联溯源标记重复）。
fn strip_inference_marker(text: &str) -> &str {
    for prefix in ["[推论]", "〔推论〕"] {
        if let Some(rest) = text.strip_prefix(prefix) {
            return rest.trim();
        }
    }
    text
}

fn verdict_marker(info: Option<&ClaimResult>) -> &'static str {
    match info.map(|result| result.verdict) {
        Some(Verdict::Verified) => "〔已溯源〕",
        Some(Verdict::Inferred) => "〔推论〕",
        Some(Verdict::Unsupported) => "〔待核实〕",
        None => "",
    }
}

fn verdict_label(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Verified => "✅ 已溯源",
        Verdict::Inferred => "⚠️ 推论",
        Verdict::Unsupported => "❌ 待核实",
    }
}

fn confidence_label(confidence: Confidence) -> &'static str {
    match confidence {
        Confidence::High => "高",
        Confidence::Medium => "中",
        Confidence::Low => "低",
    }
}

/// 自然语言日期归一化为 YYYY-MM-DD；无法解析保留原文。
fn normalize_meeting_date(text: &str, today: NaiveDate) -> String {
    parse_date(text, today)
        .map(|date| date.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::minutes::llm::{
        CustomSection, Decision, GlossaryEntry, KnowledgePoint, NextMeeting, QaPair, QuizItem, Risk,
        TaskItem, Topic,
    };
    use crate::minutes::templates::{find, DEFAULT_ID};
    use crate::minutes::traceability::{ClaimKind, ClaimResult};
    use crate::minutes::validate::FixLog;

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 8, 4).unwrap()
    }

    fn claim(text: &str, verdict: Verdict) -> ClaimResult {
        claim_of(text, ClaimKind::Decision, verdict)
    }

    fn claim_of(text: &str, kind: ClaimKind, verdict: Verdict) -> ClaimResult {
        ClaimResult {
            claim: text.to_string(),
            kind,
            verdict,
            confidence: Confidence::High,
            sources: vec!["会上确认华硕不落总灯已经结案了".to_string()],
            reason: String::new(),
        }
    }

    fn task() -> TaskItem {
        TaskItem {
            task_name: "跟进冯亚项目进度".to_string(),
            owner: "杨朋".to_string(),
            participants: "许日政".to_string(),
            deadline: "2026-08-07".to_string(),
            ..Default::default()
        }
    }

    fn render_fixture() -> MinutesDocument {
        render_with_tasks(vec![task()])
    }

    fn render_with_tasks(tasks: Vec<TaskItem>) -> MinutesDocument {
        render_with_draft(base_draft(), tasks)
    }

    fn base_draft() -> MinutesDraft {
        MinutesDraft {
            title: "路灯会议".to_string(),
            date: "2026-08-04".to_string(),
            overview: String::new(),
            decisions: vec![Decision {
                content: "华硕不落总灯已经结案".to_string(),
                basis: "会上确认".to_string(),
                effective_date: "2026-08-05".to_string(),
            }],
            topics: vec![Topic {
                title: "路灯进度".to_string(),
                discussion: "讨论了华硕项目".to_string(),
                conclusion: "继续推进".to_string(),
                disagreement: String::new(),
            }],
            custom_sections: Vec::new(),
            risks: vec![Risk {
                description: "预算还没批".to_string(),
                severity: "高".to_string(),
                mitigation: "下周补报".to_string(),
                owner: "许日政".to_string(),
            }],
            open_issues: Vec::new(),
            next_meeting: Some(NextMeeting {
                date: "下周三".to_string(),
                agenda: "预算复审".to_string(),
            }),
            ..Default::default()
        }
    }

    fn training_draft() -> MinutesDraft {
        MinutesDraft {
            objectives: vec!["掌握梯度下降".to_string()],
            knowledge_points: vec![
                KnowledgePoint {
                    title: "梯度下降".to_string(),
                    definition: "沿负梯度方向迭代".to_string(),
                    principle: "一阶优化".to_string(),
                    formula: "θ = θ - η∇L".to_string(),
                    example: "线性回归".to_string(),
                    pitfall: "学习率过大".to_string(),
                    quote: "我们沿负梯度走一步".to_string(),
                },
                KnowledgePoint {
                    title: "学习率".to_string(),
                    ..Default::default()
                },
            ],
            glossary: vec![GlossaryEntry {
                term: "学习率".to_string(),
                meaning: "每次迭代的步长".to_string(),
            }],
            qa: vec![QaPair {
                question: "学习率太大怎么办？".to_string(),
                answer: "减小学习率".to_string(),
                asker: "学员1".to_string(),
                at: "00:12:30".to_string(),
            }],
            quiz: vec![QuizItem {
                question: "梯度方向是？".to_string(),
                answer: "负梯度".to_string(),
                explanation: "沿下降最快方向".to_string(),
            }],
            assignments: vec!["复现实验".to_string()],
            ..base_draft()
        }
    }

    fn render_with_draft(draft: MinutesDraft, tasks: Vec<TaskItem>) -> MinutesDocument {
        render_with_template(draft, tasks, find(DEFAULT_ID))
    }

    fn render_with_template(
        draft: MinutesDraft,
        tasks: Vec<TaskItem>,
        template: &MinutesTemplate,
    ) -> MinutesDocument {
        let claims = vec![
            claim("华硕不落总灯已经结案", Verdict::Verified),
            claim("跟进冯亚项目进度", Verdict::Unsupported),
        ];
        render_with_claims(draft, tasks, template, claims)
    }

    fn render_with_claims(
        draft: MinutesDraft,
        tasks: Vec<TaskItem>,
        template: &MinutesTemplate,
        claims: Vec<ClaimResult>,
    ) -> MinutesDocument {
        let validation = ValidationOutcome {
            fixed_tasks: tasks,
            issues: Vec::new(),
            pass: true,
            fix_log: vec![FixLog {
                task_index: 1,
                task_name: "跟进冯亚项目进度".to_string(),
                changes: vec!["日期已归一化".to_string()],
            }],
        };
        render_minutes(
            &MinutesRenderInput {
                title: "路灯会议".to_string(),
                meeting_date: "2026-08-04".to_string(),
                project: "路灯项目".to_string(),
                source: "录音.mp3".to_string(),
                today: today(),
                attendees: vec!["许日政".to_string(), "杨朋".to_string()],
                unmatched_attendees: Vec::new(),
                draft: &draft,
                validation: &validation,
                claims: &claims,
                traceability_pass: false,
            },
            template,
        )
    }

    #[test]
    fn renders_all_twelve_blocks_in_order() {
        let md = render_fixture().markdown;
        let order = [
            "---\ntype: meeting",
            "# 会议纪要：",
            "## 核心结论",
            "## 会议议题",
            "## 决策事项",
            "## 行动项",
            "## 风险与阻碍",
            "## 处理状态",
            "## 溯源出处",
            "<summary>修订记录",
        ];
        let mut cursor = 0;
        for marker in order {
            let pos = md[cursor..]
                .find(marker)
                .unwrap_or_else(|| panic!("缺少区块 {marker}"))
                + cursor;
            cursor = pos;
        }
    }

    #[test]
    fn action_table_has_six_columns_and_default_status() {
        let md = render_fixture().markdown;
        assert!(md.contains("| 序号 | 任务名称 | 责任人 | 参与人 | 截止日期 | 状态 |"));
        assert!(md.contains("| 未开始 |"));
    }

    #[test]
    fn inline_markers_follow_verdicts() {
        let md = render_fixture().markdown;
        assert!(md.contains("〔已溯源〕"));
        assert!(md.contains("〔待核实〕"));
    }

    #[test]
    fn omits_open_issues_section_when_empty() {
        assert!(!render_fixture().markdown.contains("## 待决问题"));
    }

    #[test]
    fn frontmatter_quotes_title() {
        assert!(render_fixture().markdown.contains("title: \"路灯会议\""));
    }

    #[test]
    fn decision_numbers_are_zero_padded() {
        let md = render_fixture().markdown;
        assert!(md.contains("- 决策-01：华硕不落总灯已经结案"));
        assert!(!md.contains("- 决策-1："));
    }

    #[test]
    fn empty_tasks_render_placeholder_instead_of_table() {
        let md = render_with_tasks(Vec::new()).markdown;
        assert!(md.contains("本次会议未提取到行动项。"));
        assert!(!md.contains("| 序号 | 任务名称 |"));
    }

    #[test]
    fn omits_overview_section_when_empty() {
        // 旧纪要（无 overview）不输出空标题
        assert!(!render_fixture().markdown.contains("## 会议摘要"));
    }

    #[test]
    fn overview_renders_before_core_conclusions() {
        let draft = MinutesDraft {
            overview: "第一段：会议目的。\n\n第二段：主要结论与未决事项。".to_string(),
            ..base_draft()
        };
        let md = render_with_draft(draft, vec![task()]).markdown;
        let overview = md.find("## 会议摘要").expect("应输出会议摘要");
        let body = md
            .find("第二段：主要结论与未决事项。")
            .expect("摘要正文应原样输出");
        let core = md.find("## 核心结论").expect("应输出核心结论");
        assert!(overview < body && body < core, "摘要应在核心结论之前");
    }

    #[test]
    fn custom_sections_render_in_template_order_for_review() {
        let draft = MinutesDraft {
            custom_sections: vec![
                CustomSection {
                    heading: "评审对象与材料".to_string(),
                    markdown: "材料一".to_string(),
                },
                CustomSection {
                    heading: "评审结论".to_string(),
                    markdown: "有条件通过".to_string(),
                },
            ],
            ..base_draft()
        };
        let md = render_with_template(draft, vec![task()], find("review")).markdown;
        let first = md
            .find("## 评审对象与材料")
            .expect("应输出第一个自定义章节");
        let second = md.find("## 评审结论").expect("应输出第二个自定义章节");
        let topics = md.find("## 会议议题").unwrap();
        let decisions = md.find("## 决策事项").unwrap();
        assert!(
            first < second && second < topics && topics < decisions,
            "review 模板的自定义章节应位于议题与决策之前，且按声明顺序"
        );
        assert!(md.contains("材料一"));
        assert!(md.contains("有条件通过"));
    }

    #[test]
    fn standup_template_orders_custom_sections_and_skips_missing() {
        // 模型返回顺序与模板声明顺序相反，且缺少「本周进展」
        let draft = MinutesDraft {
            custom_sections: vec![
                CustomSection {
                    heading: "阻塞与风险".to_string(),
                    markdown: "等待预算审批".to_string(),
                },
                CustomSection {
                    heading: "上周行动项回顾".to_string(),
                    markdown: "两项已完成".to_string(),
                },
            ],
            ..base_draft()
        };
        let md = render_with_template(draft, vec![task()], find("standup")).markdown;

        let review = md.find("## 上周行动项回顾").expect("应按模板输出回顾章节");
        let blocked = md.find("## 阻塞与风险").expect("应按模板输出阻塞章节");
        let decisions = md.find("## 决策事项").expect("应输出决策事项");
        assert!(
            review < blocked && blocked < decisions,
            "自定义章节必须按模板声明顺序，而不是模型返回顺序"
        );
        assert!(!md.contains("## 本周进展"), "缺失内容不得输出空标题");
        assert!(!md.contains("## 风险与阻碍"), "standup 模板不含风险区块");
        assert!(!md.contains("## 会议议题"), "standup 模板不含议题区块");
    }

    #[test]
    fn training_template_renders_six_new_blocks_in_order() {
        let md = render_with_template(training_draft(), Vec::new(), find("training")).markdown;

        let order = [
            "## 知识框架",
            "## 知识点详解",
            "## 术语表",
            "## 课堂问答",
            "## 自测题",
            "## 课后作业",
        ];
        let mut cursor = 0;
        for marker in order {
            let pos = md[cursor..]
                .find(marker)
                .unwrap_or_else(|| panic!("缺少区块 {marker}"))
                + cursor;
            cursor = pos;
        }

        assert!(md.contains("1. 梯度下降"));
        assert!(md.contains("### 梯度下降"));
        assert!(md.contains("- 定义：沿负梯度方向迭代"));
        assert!(md.contains("- 公式：θ = θ - η∇L"));
        assert!(md.contains("> 原文（可能含语音识别误差）：我们沿负梯度走一步"));
        assert!(md.contains("| 术语 | 说明 |"));
        assert!(md.contains("| 学习率 | 每次迭代的步长 |"));
        assert!(md.contains("**Q：** 学习率太大怎么办？"));
        assert!(md.contains("**A：** 减小学习率"));
        assert!(md.contains("提问：学员1 · 00:12:30"));
        assert!(md.contains("1. 梯度方向是？"));
        assert!(md.contains("<details><summary>答案</summary>"));
        assert!(md.contains("沿下降最快方向"));
        assert!(md.contains("1. 复现实验"));
    }

    #[test]
    fn general_template_ignores_training_fields() {
        // 非培训模板即使 draft 有内容，也不得输出培训区块
        let md = render_with_template(training_draft(), Vec::new(), find(DEFAULT_ID)).markdown;
        for block in [
            "## 知识框架",
            "## 知识点详解",
            "## 术语表",
            "## 课堂问答",
            "## 自测题",
            "## 课后作业",
        ] {
            assert!(!md.contains(block), "general 模板不应输出 {block}");
        }
    }

    #[test]
    fn training_blocks_skip_empty_fields_and_sections() {
        let draft = MinutesDraft {
            knowledge_points: vec![KnowledgePoint {
                title: "仅标题".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let md = render_with_template(draft, Vec::new(), find("training")).markdown;

        assert!(md.contains("## 知识框架"));
        assert!(md.contains("## 知识点详解"));
        assert!(md.contains("### 仅标题"));
        assert!(!md.contains("- 定义："), "空字段不输出");
        assert!(!md.contains("> 原文（可能含语音识别误差）："), "空 quote 不输出");
        assert!(!md.contains("## 术语表"), "空数组不输出空标题");
        assert!(!md.contains("## 课堂问答"));
        assert!(!md.contains("## 自测题"));
        assert!(!md.contains("## 课后作业"));
    }

    #[test]
    fn knowledge_with_quote_and_verified_claim_gets_sourced_marker() {
        let draft = MinutesDraft {
            knowledge_points: vec![KnowledgePoint {
                title: "梯度下降".to_string(),
                definition: "沿负梯度方向迭代".to_string(),
                quote: "我们沿负梯度走一步".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let claims = vec![claim_of(
            "梯度下降：沿负梯度方向迭代",
            ClaimKind::Knowledge,
            Verdict::Verified,
        )];
        let md = render_with_claims(draft, Vec::new(), find("training"), claims).markdown;

        assert!(md.contains("### 梯度下降〔已溯源〕"));
        assert!(md.contains("> 原文（可能含语音识别误差）：我们沿负梯度走一步"));
    }

    #[test]
    fn knowledge_without_quote_or_match_is_marked_not_mentioned() {
        let draft = MinutesDraft {
            knowledge_points: vec![
                KnowledgePoint {
                    title: "学习率".to_string(),
                    definition: "每次迭代的步长".to_string(),
                    ..Default::default()
                },
                KnowledgePoint {
                    title: "动量".to_string(),
                    definition: "累积历史梯度".to_string(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        // 第一条原文无匹配（unsupported），第二条根本没有 claim
        let claims = vec![claim_of(
            "学习率：每次迭代的步长",
            ClaimKind::Knowledge,
            Verdict::Unsupported,
        )];
        let md = render_with_claims(draft, Vec::new(), find("training"), claims).markdown;

        assert!(md.contains("### 学习率〔原文未提及〕"));
        assert!(md.contains("### 动量〔原文未提及〕"));
        assert!(!md.contains("> 原文（可能含语音识别误差）："), "无 quote 时不输出原文行");
    }

    #[test]
    fn qa_answer_gets_verdict_marker_but_question_does_not() {
        let draft = MinutesDraft {
            qa: vec![QaPair {
                question: "学习率太大怎么办？".to_string(),
                answer: "减小学习率".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let claims = vec![claim_of("减小学习率", ClaimKind::Qa, Verdict::Verified)];
        let md = render_with_claims(draft, Vec::new(), find("training"), claims).markdown;

        assert!(md.contains("**Q：** 学习率太大怎么办？"));
        assert!(md.contains("**A：** 减小学习率〔已溯源〕"));
        assert!(!md.contains("学习率太大怎么办？〔"));
    }

    #[test]
    fn training_evidence_appendix_includes_knowledge_and_qa_sources() {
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
        let claims = vec![
            claim_of(
                "梯度下降：沿负梯度方向迭代",
                ClaimKind::Knowledge,
                Verdict::Verified,
            ),
            claim_of("减小学习率", ClaimKind::Qa, Verdict::Verified),
        ];
        let md = render_with_claims(draft, Vec::new(), find("training"), claims).markdown;

        assert!(md.contains("## 溯源出处"));
        assert!(md.contains("| 知识点 | 梯度下降：沿负梯度方向迭代 |"));
        assert!(md.contains("| 问答 | 减小学习率 |"));
    }
}
