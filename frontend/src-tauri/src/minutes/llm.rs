//! LLM 两步（step2 总结 / step3 任务拆解）— 移植自
//! `meeting_transcribe/assistant/tools/orchestrator.py:309-351` 的 prompt 与
//! `meeting_transcribe/assistant_bridge.py:259-325` 的 JSON 归一化逻辑。
//!
//! 输入使用术语纠正后的文本（已裁定偏离：Python 版在 step1 之前构造 prompt，
//! 实际喂的是未纠错原文）。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use crate::minutes::templates::MinutesTemplate;
use crate::summary::llm_client::{generate_summary, LLMProvider};
use crate::summary::CustomOpenAIConfig;

const SYSTEM_PROMPT: &str = "你是一个专业的会议记录助手。";

/// 照 assistant_bridge.py:259-269 的富结构 schema。
const STEP2_JSON_SCHEMA: &str = r#"{"title": "会议标题", "date": "YYYY-MM-DD", "overview": "150-250字会议摘要：会议目的、主要结论、未决事项", "decisions": [{"content": "决策内容", "basis": "决策依据", "effective_date": "生效时间或空"}], "topics": [{"title": "议题名", "discussion": "讨论要点", "conclusion": "结论", "disagreement": "分歧点或空"}], "custom_sections": [{"heading": "章节名", "markdown": "正文"}], "risks": [{"description": "风险描述", "severity": "高/中/低", "mitigation": "缓解措施", "owner": "负责人"}], "open_issues": ["待决问题"], "next_meeting": {"date": "下次会议日期或空", "agenda": "议程"}, "objectives": ["学习目标"], "knowledge_points": [{"title": "知识点名", "definition": "定义", "principle": "原理", "formula": "公式与单位", "example": "例子", "pitfall": "常见误区", "quote": "原文引用"}], "glossary": [{"term": "术语", "meaning": "说明"}], "qa": [{"question": "问题", "answer": "回答", "asker": "提问人", "at": "时间"}], "quiz": [{"question": "题目", "answer": "答案", "explanation": "解析"}], "assignments": ["课后作业"]}"#;

/// STEP2_JSON_SCHEMA 中的占位值；模型只回显 schema 时据此识别。
const PLACEHOLDER_TITLE: &str = "会议标题";
const PLACEHOLDER_DECISION: &str = "决策内容";
const PLACEHOLDER_OVERVIEW: &str = "150-250字会议摘要：会议目的、主要结论、未决事项";
const PLACEHOLDER_OBJECTIVE: &str = "学习目标";
const PLACEHOLDER_KNOWLEDGE_TITLE: &str = "知识点名";
const PLACEHOLDER_TERM: &str = "术语";
const PLACEHOLDER_QUESTION: &str = "问题";
const PLACEHOLDER_QUIZ_QUESTION: &str = "题目";
const PLACEHOLDER_ASSIGNMENT: &str = "课后作业";

/// reasoning 模型在 JSON 前输出的思考标记（照 qwen_client.py:81-86）。
const REASONING_MARKERS: &[&str] = &[
    "Here's a thinking process:",
    "Here is the thinking process:",
    "Thinking process:",
    "Let me think about this",
    "好的，我来分析一下",
    "我来处理这个任务",
    "让我思考一下",
    "首先",
];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Decision {
    pub content: String,
    pub basis: String,
    pub effective_date: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Topic {
    pub title: String,
    pub discussion: String,
    pub conclusion: String,
    pub disagreement: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Risk {
    pub description: String,
    pub severity: String,
    pub mitigation: String,
    pub owner: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NextMeeting {
    pub date: String,
    pub agenda: String,
}

/// 模板驱动的附加章节；`heading` 为二级标题，`markdown` 为正文。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomSection {
    pub heading: String,
    pub markdown: String,
}

/// 培训模板的知识点；`title` 为必填，其余字段可空。
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct KnowledgePoint {
    #[serde(alias = "标题", alias = "名称")]
    pub title: String,
    #[serde(alias = "定义")]
    pub definition: String,
    #[serde(alias = "原理")]
    pub principle: String,
    #[serde(alias = "公式")]
    pub formula: String,
    #[serde(alias = "例子", alias = "示例")]
    pub example: String,
    #[serde(alias = "误区", alias = "常见误区")]
    pub pitfall: String,
    #[serde(alias = "原文", alias = "引用")]
    pub quote: String,
}

impl KnowledgePoint {
    /// 溯源声明的规范文本；编排与渲染必须用同一格式，否则查不到 verdict。
    pub fn claim_text(&self) -> String {
        format!("{}：{}", self.title, self.definition)
    }
}

/// 术语表条目；`term` 为必填。
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct GlossaryEntry {
    #[serde(alias = "术语")]
    pub term: String,
    #[serde(alias = "说明", alias = "解释", alias = "含义")]
    pub meaning: String,
}

/// 课堂问答；`question` 与 `answer` 均必填。
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct QaPair {
    #[serde(alias = "问题", alias = "提问")]
    pub question: String,
    #[serde(alias = "回答", alias = "答案")]
    pub answer: String,
    #[serde(alias = "提问人", alias = "提问者")]
    pub asker: String,
    #[serde(alias = "时间", alias = "时间戳")]
    pub at: String,
}

/// 自测题；本任务只解析与渲染，生成在后续任务。
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct QuizItem {
    #[serde(alias = "题目", alias = "问题")]
    pub question: String,
    #[serde(alias = "答案")]
    pub answer: String,
    #[serde(alias = "解析", alias = "说明")]
    pub explanation: String,
}

/// step2 的富结构；旧模型返回扁平字符串时由 `parse_step2_json` 升为对象。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MinutesDraft {
    pub title: String,
    pub date: String,
    /// 150-250 字会议摘要，供未参会者快速了解整场会议。
    pub overview: String,
    pub decisions: Vec<Decision>,
    pub topics: Vec<Topic>,
    pub custom_sections: Vec<CustomSection>,
    pub risks: Vec<Risk>,
    pub open_issues: Vec<String>,
    pub next_meeting: Option<NextMeeting>,
    /// 以下为培训模板字段；其他模板要求模型输出空数组。
    pub objectives: Vec<String>,
    pub knowledge_points: Vec<KnowledgePoint>,
    pub glossary: Vec<GlossaryEntry>,
    pub qa: Vec<QaPair>,
    pub quiz: Vec<QuizItem>,
    pub assignments: Vec<String>,
}

/// step3 的单条行动项。中英文键都接受（模型常按 prompt 返回中文键）。
#[derive(Default, Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TaskItem {
    #[serde(alias = "任务名称", alias = "taskName")]
    pub task_name: String,
    #[serde(alias = "责任人")]
    pub owner: String,
    #[serde(alias = "参与人")]
    pub participants: String,
    #[serde(alias = "截止日期", alias = "结束日期")]
    pub deadline: String,
    #[serde(alias = "描述")]
    pub description: String,
    #[serde(alias = "风险点")]
    pub risk: String,
    #[serde(alias = "难度点")]
    pub difficulty: String,
    #[serde(alias = "需协助点", alias = "help")]
    pub help_needed: String,
}

/// LLM 调用的统一模型配置（URL / Key / 协议 / 模型）。
pub struct LlmParams<'a> {
    pub client: &'a reqwest::Client,
    pub config: &'a CustomOpenAIConfig,
    /// 在途请求的取消令牌；点「停止」可中断 HTTP 调用。
    pub cancel: Option<&'a CancellationToken>,
}

/// 两次调用的用量相加；任一侧缺失时保留有值的一侧。
pub(crate) fn merge_usage(
    first: Option<(u32, u32)>,
    second: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    match (first, second) {
        (Some((a_in, a_out)), Some((b_in, b_out))) => Some((a_in + b_in, a_out + b_out)),
        (Some(usage), None) | (None, Some(usage)) => Some(usage),
        (None, None) => None,
    }
}

async fn call_llm(
    params: &LlmParams<'_>,
    user_prompt: &str,
) -> Result<(String, Option<(u32, u32)>), String> {
    let completion = generate_summary(
        params.client,
        &LLMProvider::CustomOpenAI,
        &params.config.model,
        params.config.api_key.as_deref().unwrap_or(""),
        SYSTEM_PROMPT,
        user_prompt,
        None,
        Some(params.config.endpoint.as_str()),
        params.config.protocol,
        Some(8192),
        Some(0.3),
        None,
        params.cancel,
    )
    .await
    .map_err(|error| format!("调用大模型失败：{error}"))?;
    let usage = completion.usage;
    // content 为 null 时 completion.content 是空串，回退 reasoning_content（照 qwen_client.py:69-75）
    if !completion.content.trim().is_empty() {
        return Ok((completion.content, usage));
    }
    if completion.reasoning.trim().is_empty() {
        return Err("大模型返回内容为空，请检查模型设置或稍后重试".to_string());
    }
    // reasoning 里可能有草稿/示例围栏，优先取结束位置最靠后的合法 JSON
    Ok((
        last_json_text(&completion.reasoning).unwrap_or(completion.reasoning),
        usage,
    ))
}

/// step2：会议总结。Python 版解析失败按空结构处理，这里返回可读错误。
pub async fn summarize(
    params: &LlmParams<'_>,
    corrected_text: &str,
    template: &MinutesTemplate,
) -> Result<(MinutesDraft, Option<(u32, u32)>), String> {
    let (raw, usage) = call_llm(params, &step2_prompt(corrected_text, template)).await?;
    let mut draft = parse_step2_json(&raw)
        .ok_or_else(|| "纪要总结返回内容无法解析为 JSON".to_string())?;
    if is_schema_echo(&draft) {
        return Err("大模型只返回了示例结构，请重试".to_string());
    }
    // 培训模板：讲师自问自答不是学员提问，丢弃；asker 为空（无法确定）保留。
    if template.id == crate::minutes::templates::TRAINING_ID {
        retain_student_qa(&mut draft.qa);
    }
    Ok((draft, usage))
}

/// step3：任务拆解。解析失败重试一次（照 assistant_bridge.py:314-325）。
pub async fn extract_tasks(
    params: &LlmParams<'_>,
    corrected_text: &str,
) -> Result<(Vec<TaskItem>, Option<(u32, u32)>), String> {
    let prompt = step3_prompt(corrected_text);
    let (raw, usage) = call_llm(params, &prompt).await?;
    if let Some(value) = extract_json(&raw, false) {
        return Ok((tasks_from_value(&value), usage));
    }
    let (raw, retry_usage) = call_llm(params, &prompt).await?;
    Ok((parse_step3_json(&raw), merge_usage(usage, retry_usage)))
}

/// 培训模板：基于知识点与原文生成自测题。解析失败返回空，不拖垮主纪要。
pub async fn extract_quiz(
    params: &LlmParams<'_>,
    knowledge_points: &[KnowledgePoint],
    corrected_text: &str,
) -> Result<Vec<QuizItem>, String> {
    let (raw, _usage) = call_llm(params, &quiz_prompt(knowledge_points, corrected_text)).await?;
    Ok(parse_quiz_response(&raw))
}

fn quiz_prompt(knowledge_points: &[KnowledgePoint], corrected_text: &str) -> String {
    let points = knowledge_points
        .iter()
        .map(|point| format!("- {}：{}", point.title, point.definition))
        .collect::<Vec<_>>()
        .join("\n");
    let points = if points.is_empty() {
        "（无单独知识点，请从原文提炼）".to_string()
    } else {
        points
    };
    format!(
        "请根据以下培训内容与知识点，生成 6 道中文自测题（多生成几道便于筛选）。\n\n\
         ## 知识点\n{points}\n\n\
         ## 原始文本\n{corrected_text}\n\n\
         要求：\n\
         - 每题包含 question（题目）、answer（答案）、explanation（解析）三个字段；\n\
         - 题目不得直接抄录原文超过 15 字，必须改写；\n\
         - 答案必须能在原文或知识点中找到依据，不要编造；\n\
         - 不要出没有唯一答案的题（避免「谈谈你的理解」这类开放题）；\n\
         - 只输出 JSON 数组，不要输出其他文字。\n\n\
         示例：\n[{{\"question\":\"题目\",\"answer\":\"答案\",\"explanation\":\"解析\"}}]"
    )
}

/// 解析自测题响应；非数组或非 JSON 返回空。
fn parse_quiz_response(raw: &str) -> Vec<QuizItem> {
    let Some(value) = extract_json(raw, false) else {
        return Vec::new();
    };
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    let quiz = items
        .iter()
        .filter_map(|item| serde_json::from_value::<QuizItem>(item.clone()).ok())
        .collect();
    filter_quiz(quiz)
}

/// 培训模板：只保留学员提问，丢弃讲师自问自答；asker 为空时无法判定，保留。
fn retain_student_qa(qa: &mut Vec<QaPair>) {
    qa.retain(|pair| !pair.asker.trim().starts_with("讲师"));
}

/// 确定性过滤：空题/答案、问答相同、重复题目；不足 3 题整体丢弃（宁缺毋滥）。
fn filter_quiz(items: Vec<QuizItem>) -> Vec<QuizItem> {
    let mut seen = std::collections::HashSet::new();
    let filtered: Vec<QuizItem> = items
        .into_iter()
        .filter(|item| {
            let question = item.question.trim();
            let answer = item.answer.trim();
            !question.is_empty() && !answer.is_empty() && question != answer
        })
        .filter(|item| seen.insert(item.question.trim().to_string()))
        .collect();
    if filtered.len() < 3 {
        Vec::new()
    } else {
        filtered
    }
}

fn step2_prompt(corrected_text: &str, template: &MinutesTemplate) -> String {
    let mut prompt = format!(
        "请根据以下会议记录原文，为没有参会的同事写一份完整会议纪要（会议类型：{}）。\n\n\
         ## 原始文本\n{corrected_text}\n\n\
         写作要求（按顺序完成）：\n\
         1. **会议摘要**（overview）：{}，让未参会者读完就知道这场会解决了什么、还差什么。\n\
         2. **会议标题**（title，10-20 字概括核心目的）与**会议日期**（date，YYYY-MM-DD）。\n\
         3. **分议题**（topics）：每个议题的讨论要点、结论、分歧点各 80-150 字，写清前因后果与判断依据。\n\
         4. **决策**（decisions）：只记录会上明确拍板或分工的事项，写清内容、依据、生效时间。\n\
         5. **风险与阻碍**（risks）：影响目标达成的问题，附严重度、缓解措施、负责人。\n\
         6. **待决问题**（open_issues）：会上没有结论、需要后续确认的事项。\n\
         7. **下次会议**（next_meeting）：日期与议程，无则给 null。\n",
        template.name, template.overview_hint
    );
    let is_training = template.id == crate::minutes::templates::TRAINING_ID;
    if is_training {
        // 培训模板用专用数组承载章节，不再让模型重复产出 custom_sections。
        prompt.push_str(
            "\n**培训模板字段要求**：\n\
             - 学习目标（objectives）：≤5 条；\n\
             - 知识点（knowledge_points）：≤12 条，按概念层级组织，每个知识点给定义、原理、\
             公式（含单位）、例子、常见误区、原文引用（quote 取原文中最能支撑该知识点、且语义\
             可读的一句，≤60 字，不受上文 15 字复述限制；可修正明显识别错字，但不得改写句意；\
             若原文中没有语义可读的句子，quote 留空字符串，不要硬凑）；\n\
             - 术语表（glossary）：≤15 条；\n\
             - 课堂问答（qa）：≤10 条，只记录学员提出的问题（asker 必须是学员角色名，如「学员1」）；\
             讲师的自问自答、设问不记录；无法确定提问人时 asker 留空；question 与 answer 成对，\
             尽量记录时间；\n\
             - 自测题（quiz）：输出空数组，稍后单独生成；\n\
             - 课后作业（assignments）：≤6 条；\n\
             - decisions、topics、risks、open_issues、next_meeting 一律输出空数组或 null，\
             本次只产出课程类字段。\n",
        );
    } else if !template.custom_sections.is_empty() {
        prompt.push_str(
            "\n**自定义章节**（custom_sections）：为下列每个章节产出一条 `custom_sections` 项，\
             `heading` 必须与标题完全一致；没有内容则省略该条，不要输出空章节：\n",
        );
        for spec in template.custom_sections {
            prompt.push_str(&format!("- {}：{}\n", spec.heading, spec.hint));
        }
    }
    if !is_training {
        prompt.push_str(
            "\n**非培训模板**：objectives、knowledge_points、glossary、qa、quiz、assignments \
             一律输出空数组，不要自由发挥。\n",
        );
    }
    if !template.extra_instructions.is_empty() {
        prompt.push_str(&format!(
            "\n**本类型附加要求**：{}\n",
            template.extra_instructions
        ));
    }
    prompt.push_str(
        "\n严禁：\n\
         - 使用「本次会议就……进行了深入讨论」「与会人员一致认为」等空泛套话；\n\
         - 直接复述原文超过 15 字，必须改写为自己的话；\n\
         - 编造人名、日期、数字——这些信息只能来自原文；\n\
         - 把没有结论的讨论写成决策。\n\
         属推断的内容请在句首标注「[推论]」。\n\n\
         必须输出 JSON，字段：overview, title, date, decisions, topics, risks, open_issues, next_meeting, custom_sections, objectives, knowledge_points, glossary, qa, quiz, assignments。\n\
         请严格以 JSON 输出（不要输出其他文字），无内容的数组给空数组：",
    );
    prompt.push_str(STEP2_JSON_SCHEMA);
    prompt
}

fn step3_prompt(corrected_text: &str) -> String {
    const EXAMPLE: &str = r#"[
  {
    "task_name": "动词开头的任务描述",
    "责任人": "唯一责任人姓名",
    "参与人": "参与人姓名（多人用英文逗号分隔）",
    "截止日期": "保持原始格式"
  }
]"#;
    format!(
        "请从以下会议记录中提取所有行动项（action items）：\n\n\
         ## 原始文本\n{corrected_text}\n\n\
         请输出 JSON 格式的行动项列表：\n```json\n{EXAMPLE}\n```\n\n\
         要求：\n\
         - 每项任务只有一个主责任人\n\
         - 任务名称以动词开头（评估/确认/完成/启动/提交等）\n\
         - 截止日期保持原文格式（后续自动转换）\n\
         - 如无行动项，输出空列表"
    )
}

/// 解析 step2 富结构；无法提取 JSON 对象时返回 None。
pub fn parse_step2_json(raw: &str) -> Option<MinutesDraft> {
    let value = extract_json(raw, true)?;
    let obj = value.as_object()?;

    Some(MinutesDraft {
        title: first_str(obj, &["title", "会议标题"]),
        date: first_str(obj, &["date", "会议日期"]),
        overview: first_str(obj, &["overview", "会议摘要"]),
        decisions: norm_items(
            obj,
            &["decisions", "核心决策"],
            "content",
            &["basis", "effective_date"],
        )
        .into_iter()
        .map(|item| Decision {
            content: map_str(&item, "content"),
            basis: map_str(&item, "basis"),
            effective_date: map_str(&item, "effective_date"),
        })
        .collect(),
        topics: norm_items(
            obj,
            &["topics", "详细议题"],
            "title",
            &["discussion", "conclusion", "disagreement"],
        )
        .into_iter()
        .map(|item| Topic {
            title: map_str(&item, "title"),
            discussion: map_str(&item, "discussion"),
            conclusion: map_str(&item, "conclusion"),
            disagreement: map_str(&item, "disagreement"),
        })
        .collect(),
        custom_sections: parse_custom_sections(obj),
        risks: norm_items(
            obj,
            &["risks", "风险与阻碍"],
            "description",
            &["severity", "mitigation", "owner"],
        )
        .into_iter()
        .map(|item| Risk {
            description: map_str(&item, "description"),
            severity: map_str(&item, "severity"),
            mitigation: map_str(&item, "mitigation"),
            owner: map_str(&item, "owner"),
        })
        .collect(),
        open_issues: first_array(obj, &["open_issues", "待决问题", "待决事项"])
            .into_iter()
            .flatten()
            .map(|item| value_text(Some(item)))
            .filter(|text| !text.is_empty())
            .collect(),
        next_meeting: parse_next_meeting(obj),
        objectives: first_array(obj, &["objectives", "学习目标"])
            .into_iter()
            .flatten()
            .map(|item| value_text(Some(item)))
            .filter(|text| !text.is_empty())
            .collect(),
        knowledge_points: parse_knowledge_points(obj),
        glossary: parse_glossary(obj),
        qa: parse_qa(obj),
        quiz: parse_quiz(obj),
        assignments: first_array(obj, &["assignments", "课后作业", "作业"])
            .into_iter()
            .flatten()
            .map(|item| value_text(Some(item)))
            .filter(|text| !text.is_empty())
            .collect(),
    })
}

/// 知识点缺 title 跳过；其余字段缺失按空串。
fn parse_knowledge_points(obj: &Map<String, Value>) -> Vec<KnowledgePoint> {
    first_array(obj, &["knowledge_points", "知识点"])
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let point = item.as_object()?;
                    let title = first_str(point, &["title", "标题", "名称"]);
                    (!title.is_empty()).then(|| KnowledgePoint {
                        title,
                        definition: first_str(point, &["definition", "定义"]),
                        principle: first_str(point, &["principle", "原理"]),
                        formula: first_str(point, &["formula", "公式"]),
                        example: first_str(point, &["example", "例子", "示例"]),
                        pitfall: first_str(point, &["pitfall", "误区", "常见误区"]),
                        quote: first_str(point, &["quote", "原文", "引用"]),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 术语缺 term 跳过。
fn parse_glossary(obj: &Map<String, Value>) -> Vec<GlossaryEntry> {
    first_array(obj, &["glossary", "术语表", "术语"])
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let entry = item.as_object()?;
                    let term = first_str(entry, &["term", "术语"]);
                    (!term.is_empty()).then(|| GlossaryEntry {
                        term,
                        meaning: first_str(entry, &["meaning", "说明", "解释", "含义", "释义"]),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 问答缺 question 或 answer 跳过。
fn parse_qa(obj: &Map<String, Value>) -> Vec<QaPair> {
    first_array(obj, &["qa", "问答", "课堂问答"])
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let pair = item.as_object()?;
                    let question = first_str(pair, &["question", "问题"]);
                    let answer = first_str(pair, &["answer", "回答", "答案"]);
                    (!question.is_empty() && !answer.is_empty()).then(|| QaPair {
                        question,
                        answer,
                        asker: first_str(pair, &["asker", "提问人", "提问者"]),
                        at: first_str(pair, &["at", "时间", "时间戳"]),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 自测题缺 question 跳过；本任务只解析，不生成。
fn parse_quiz(obj: &Map<String, Value>) -> Vec<QuizItem> {
    first_array(obj, &["quiz", "自测题"])
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let quiz = item.as_object()?;
                    let question = first_str(quiz, &["question", "题目", "问题"]);
                    (!question.is_empty()).then(|| QuizItem {
                        question,
                        answer: first_str(quiz, &["answer", "答案"]),
                        explanation: first_str(quiz, &["explanation", "解析", "说明"]),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 模板自定义章节：缺 heading 或正文为空时跳过，不让整次解析失败。
fn parse_custom_sections(obj: &Map<String, Value>) -> Vec<CustomSection> {
    obj.get("custom_sections")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let section = item.as_object()?;
                    let heading = first_str(section, &["heading", "章节名"]);
                    let markdown = first_str(section, &["markdown", "正文"]);
                    (!heading.is_empty() && !markdown.is_empty())
                        .then_some(CustomSection { heading, markdown })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 只回显了 step2 schema 占位（reasoning 被截断时常见）：标题与全部决策都是占位值，
/// 或摘要就是 schema 里的占位说明。
fn is_schema_echo(draft: &MinutesDraft) -> bool {
    let decisions_echo = !draft.decisions.is_empty()
        && draft
            .decisions
            .iter()
            .all(|decision| decision.content == PLACEHOLDER_DECISION);
    (draft.title == PLACEHOLDER_TITLE && decisions_echo)
        || draft.overview == PLACEHOLDER_OVERVIEW
        || new_fields_echo_schema(draft)
}

/// 新增数组全部是 schema 占位值（且至少一个非空）时，同样视为回显。
fn new_fields_echo_schema(draft: &MinutesDraft) -> bool {
    let checks = [
        (!draft.objectives.is_empty()).then(|| {
            draft
                .objectives
                .iter()
                .all(|item| item.as_str() == PLACEHOLDER_OBJECTIVE)
        }),
        (!draft.knowledge_points.is_empty()).then(|| {
            draft
                .knowledge_points
                .iter()
                .all(|point| point.title == PLACEHOLDER_KNOWLEDGE_TITLE)
        }),
        (!draft.glossary.is_empty())
            .then(|| draft.glossary.iter().all(|entry| entry.term == PLACEHOLDER_TERM)),
        (!draft.qa.is_empty())
            .then(|| draft.qa.iter().all(|pair| pair.question == PLACEHOLDER_QUESTION)),
        (!draft.quiz.is_empty())
            .then(|| draft.quiz.iter().all(|item| item.question == PLACEHOLDER_QUIZ_QUESTION)),
        (!draft.assignments.is_empty()).then(|| {
            draft
                .assignments
                .iter()
                .all(|item| item.as_str() == PLACEHOLDER_ASSIGNMENT)
        }),
    ];
    let present: Vec<bool> = checks.into_iter().flatten().collect();
    !present.is_empty() && present.iter().all(|flag| *flag)
}

/// 解析 step3；接受数组或 `{tasks|行动项}` 包装对象，脏元素跳过而非整体失败。
pub fn parse_step3_json(raw: &str) -> Vec<TaskItem> {
    extract_json(raw, false)
        .map(|value| tasks_from_value(&value))
        .unwrap_or_default()
}

fn tasks_from_value(value: &Value) -> Vec<TaskItem> {
    let items: &[Value] = match value {
        Value::Array(items) => items,
        // 照 Python 的 a or b：tasks 为 null/空数组时回退到行动项
        Value::Object(obj) => first_array(obj, &["tasks", "行动项"])
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        _ => &[],
    };
    items
        .iter()
        .filter_map(|item| serde_json::from_value(item.clone()).ok())
        .collect()
}

/// 剥思考前缀、剥代码围栏、整体解析失败时扫描所有 `{`/`[` 起点，
/// 取结束位置最靠后的合法 JSON（照 qwen_client.py:104-156）。
fn extract_json(raw: &str, want_object: bool) -> Option<Value> {
    if raw.trim().is_empty() {
        return None;
    }
    let content = strip_code_fence(strip_reasoning_preamble(raw));

    if let Ok(value) = serde_json::from_str::<Value>(&content) {
        if !want_object || value.is_object() {
            return Some(value);
        }
    }

    let mut best: Option<(usize, Value)> = None;
    for (start, _) in content.match_indices(|c: char| c == '{' || c == '[') {
        let mut stream = serde_json::Deserializer::from_str(&content[start..]).into_iter::<Value>();
        if let Some(Ok(value)) = stream.next() {
            if want_object && !value.is_object() {
                continue;
            }
            let end = start + stream.byte_offset();
            if best.as_ref().is_none_or(|(best_end, _)| end > *best_end) {
                best = Some((end, value));
            }
        }
    }
    best.map(|(_, value)| value)
}

/// reasoning 文本常含草稿/示例围栏：扫描全文，取结束位置最靠后的合法 JSON。
fn last_json_text(raw: &str) -> Option<String> {
    let mut best: Option<(usize, Value)> = None;
    for (start, _) in raw.match_indices(|c: char| c == '{' || c == '[') {
        let mut stream = serde_json::Deserializer::from_str(&raw[start..]).into_iter::<Value>();
        if let Some(Ok(value)) = stream.next() {
            let end = start + stream.byte_offset();
            if best.as_ref().is_none_or(|(best_end, _)| end > *best_end) {
                best = Some((end, value));
            }
        }
    }
    best.map(|(_, value)| value.to_string())
}

fn strip_reasoning_preamble(content: &str) -> &str {
    let json_start = content.find(['{', '[']);
    for marker in REASONING_MARKERS {
        let Some(idx) = content.find(marker) else {
            continue;
        };
        // 标记出现在 JSON 内部（如 "content":"首先确认…"）时不得截断
        if json_start.is_none_or(|start| idx >= start) {
            continue;
        }
        let after_marker = &content[idx + marker.len()..];
        if let Some(offset) = after_marker.find(['{', '[']) {
            return &after_marker[offset..];
        }
    }
    content
}

fn strip_code_fence(content: &str) -> String {
    let fenced = content
        .split("```json")
        .nth(1)
        .or_else(|| content.split("```").nth(1));
    match fenced {
        Some(rest) => rest
            .split("```")
            .next()
            .unwrap_or(rest)
            .trim()
            .to_string(),
        None => content.to_string(),
    }
}

/// Python 用 `a or b` 取值，空数组/空串会回退到中文键。
fn first_array<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Vec<Value>> {
    keys.iter()
        .filter_map(|key| obj.get(*key))
        .find_map(|value| value.as_array().filter(|items| !items.is_empty()))
}

fn first_str(obj: &Map<String, Value>, keys: &[&str]) -> String {
    keys.iter()
        .filter_map(|key| obj.get(*key))
        .map(|value| value_text(Some(value)))
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

fn parse_next_meeting(obj: &Map<String, Value>) -> Option<NextMeeting> {
    let meeting = ["next_meeting", "下次会议"]
        .iter()
        .filter_map(|key| obj.get(*key))
        .find_map(|value| value.as_object().filter(|map| !map.is_empty()))?;
    let date = first_str(meeting, &["date", "日期"]);
    // agenda 为数组时用「；」拼接（照 assistant_bridge.py:482-484）
    let agenda = match meeting.get("agenda").or_else(|| meeting.get("议程")) {
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| value_text(Some(item)))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("；"),
        other => value_text(other),
    };
    (!date.is_empty() || !agenda.is_empty()).then_some(NextMeeting { date, agenda })
}

/// 把扁平字符串列表或对象列表统一归一化为对象列表（照 _norm_str_list）。
fn norm_items(
    obj: &Map<String, Value>,
    keys: &[&str],
    primary: &str,
    extras: &[&str],
) -> Vec<Map<String, Value>> {
    let Some(items) = first_array(obj, keys) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let mut normalized = Map::new();
            match item {
                Value::Object(source) => {
                    normalized.insert(primary.to_string(), Value::String(map_str(source, primary)));
                    for extra in extras {
                        normalized.insert((*extra).to_string(), Value::String(map_str(source, extra)));
                    }
                }
                Value::Null => return None,
                other => {
                    normalized.insert(primary.to_string(), Value::String(value_text(Some(other))));
                    for extra in extras {
                        normalized.insert((*extra).to_string(), Value::String(String::new()));
                    }
                }
            }
            Some(normalized)
        })
        .collect()
}

fn map_str(map: &Map<String, Value>, key: &str) -> String {
    value_text(map.get(key))
}

fn value_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.trim().to_string(),
        Some(other) => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_usage_across_calls() {
        assert_eq!(merge_usage(Some((10, 20)), Some((30, 40))), Some((40, 60)));
        assert_eq!(merge_usage(Some((10, 20)), None), Some((10, 20)));
        assert_eq!(merge_usage(None, Some((30, 40))), Some((30, 40)));
        assert_eq!(merge_usage(None, None), None);
    }

    #[test]
    fn step2_prompt_injects_template_instructions_and_custom_sections() {
        use crate::minutes::templates::find;

        let prompt = step2_prompt("原文", find("review"));
        assert!(prompt.contains("结论必须明确写通过/有条件通过/不通过"));
        assert!(prompt.contains("评审对象与材料"));
        assert!(prompt.contains("评审结论"));
        assert!(prompt.contains("150-250 字"));
        // 末尾字段清单必须覆盖全部顶层键
        assert!(prompt.contains(
            "overview, title, date, decisions, topics, risks, open_issues, next_meeting, custom_sections, objectives, knowledge_points, glossary, qa, quiz, assignments"
        ));
        // 非培训模板要求新字段输出空数组
        assert!(prompt.contains("一律输出空数组"));

        // general 无自定义章节时不注入章节清单
        let general = step2_prompt("原文", find("general"));
        assert!(!general.contains("自定义章节"));
        assert!(general.contains("必须输出 JSON，字段："));
    }

    #[test]
    fn training_prompt_requires_new_fields_and_skips_custom_sections() {
        use crate::minutes::templates::find;

        let prompt = step2_prompt("原文", find("training"));
        assert!(prompt.contains("知识点（knowledge_points）：≤12 条"));
        assert!(prompt.contains("课堂问答（qa）：≤10 条"));
        assert!(prompt.contains("术语表（glossary）：≤15 条"));
        assert!(prompt.contains("学习目标（objectives）：≤5 条"));
        assert!(prompt.contains("课后作业（assignments）：≤6 条"));
        assert!(prompt.contains("语义可读"));
        assert!(prompt.contains("quote 留空字符串"));
        assert!(prompt.contains("≤60 字"));
        assert!(prompt.contains("只记录学员提出的问题"));
        assert!(prompt.contains("讲师的自问自答、设问不记录"));
        assert!(prompt.contains(
            "decisions、topics、risks、open_issues、next_meeting 一律输出空数组或 null"
        ));
        assert!(!prompt.contains("自定义章节"), "培训模板不再走 custom_sections");
        // 培训模板不要求课程类字段为空，只要求会议类字段为空
        assert!(!prompt.contains(
            "objectives、knowledge_points、glossary、qa、quiz、assignments 一律输出空数组"
        ));
    }

    #[test]
    fn training_qa_keeps_only_student_questions() {
        let mut qa = vec![
            QaPair {
                question: "开关频率怎么定？".into(),
                answer: "看损耗".into(),
                asker: "学员1".into(),
                at: "00:12:30".into(),
            },
            QaPair {
                question: "对吧？".into(),
                answer: "对".into(),
                asker: "讲师".into(),
                at: String::new(),
            },
            QaPair {
                question: "这个呢？".into(),
                answer: "这样".into(),
                asker: " 讲师1".into(),
                at: String::new(),
            },
            QaPair {
                question: "谁问的？".into(),
                answer: "不清楚".into(),
                asker: String::new(),
                at: String::new(),
            },
        ];
        retain_student_qa(&mut qa);
        assert_eq!(qa.len(), 2);
        assert_eq!(qa[0].asker, "学员1");
        assert!(qa[1].asker.is_empty());
    }

    #[test]
    fn parses_rich_step2_schema() {
        let raw = r#"{"title":"路灯会议","date":"2026-08-04","decisions":[{"content":"结案","basis":"会上确认","effective_date":""}],"topics":[],"risks":[],"open_issues":[],"next_meeting":null}"#;
        let d = parse_step2_json(raw).unwrap();
        assert_eq!(d.title, "路灯会议");
        assert_eq!(d.decisions[0].content, "结案");
        // agenda 为数组时用「；」拼接
        let agenda = parse_step2_json(r#"{"next_meeting":{"agenda":["预算","排期"]}}"#)
            .unwrap()
            .next_meeting
            .unwrap()
            .agenda;
        assert_eq!(agenda, "预算；排期");
    }

    #[test]
    fn parses_overview_and_custom_sections() {
        let raw = r#"{"title":"评审会","overview":"第一段\n\n第二段","custom_sections":[{"heading":"评审结论","markdown":"通过"},{"heading":"","markdown":"缺标题跳过"},{"heading":"空正文","markdown":"   "}]}"#;
        let d = parse_step2_json(raw).unwrap();
        assert_eq!(d.overview, "第一段\n\n第二段");
        assert_eq!(d.custom_sections.len(), 1);
        assert_eq!(d.custom_sections[0].heading, "评审结论");
        assert_eq!(d.custom_sections[0].markdown, "通过");
    }

    #[test]
    fn missing_overview_and_custom_sections_default_to_empty() {
        let d = parse_step2_json(r#"{"title":"A"}"#).unwrap();
        assert!(d.overview.is_empty());
        assert!(d.custom_sections.is_empty());
        // 空白摘要按空串处理
        let blank = parse_step2_json(r#"{"overview":"   "}"#).unwrap();
        assert!(blank.overview.is_empty());
    }

    #[test]
    fn parses_training_fields_and_skips_incomplete_entries() {
        let raw = r#"{
            "objectives": ["掌握梯度下降", "  ", "理解学习率"],
            "knowledge_points": [
                {"title": "梯度下降", "definition": "沿梯度反方向迭代", "formula": "θ=θ-η∇L", "quote": "我们沿负梯度走一步"},
                {"definition": "缺标题应跳过"}
            ],
            "glossary": [
                {"term": "学习率", "meaning": "步长"},
                {"meaning": "缺术语应跳过"}
            ],
            "qa": [
                {"question": "学习率太大怎么办？", "answer": "减小学习率", "asker": "学员1", "at": "00:12:30"},
                {"question": "缺回答应跳过", "answer": "  "}
            ],
            "quiz": [
                {"question": "梯度方向是？", "answer": "负梯度", "explanation": "沿下降最快方向"},
                {"answer": "缺题目应跳过"}
            ],
            "assignments": ["复现实验", ""]
        }"#;
        let draft = parse_step2_json(raw).unwrap();
        assert_eq!(draft.objectives, vec!["掌握梯度下降", "理解学习率"]);
        assert_eq!(draft.knowledge_points.len(), 1);
        assert_eq!(draft.knowledge_points[0].title, "梯度下降");
        assert_eq!(draft.knowledge_points[0].quote, "我们沿负梯度走一步");
        assert_eq!(draft.glossary.len(), 1);
        assert_eq!(draft.glossary[0].term, "学习率");
        assert_eq!(draft.qa.len(), 1);
        assert_eq!(draft.qa[0].asker, "学员1");
        assert_eq!(draft.qa[0].at, "00:12:30");
        assert_eq!(draft.quiz.len(), 1);
        assert_eq!(draft.quiz[0].explanation, "沿下降最快方向");
        assert_eq!(draft.assignments, vec!["复现实验"]);
    }

    #[test]
    fn missing_training_fields_default_to_empty() {
        let draft = parse_step2_json(r#"{"title":"A"}"#).unwrap();
        assert!(draft.objectives.is_empty());
        assert!(draft.knowledge_points.is_empty());
        assert!(draft.glossary.is_empty());
        assert!(draft.qa.is_empty());
        assert!(draft.quiz.is_empty());
        assert!(draft.assignments.is_empty());
    }

    #[test]
    fn accepts_legacy_chinese_keys() {
        let raw = r#"{"核心决策":["结案"],"详细议题":[{"title":"进度","conclusion":"继续"}],"风险与阻碍":["预算未批"]}"#;
        let d = parse_step2_json(raw).unwrap();
        assert_eq!(d.decisions[0].content, "结案");
        assert_eq!(d.topics[0].title, "进度");
        assert_eq!(d.risks[0].description, "预算未批");
    }

    #[test]
    fn tolerates_json_inside_code_fence_and_prose() {
        let raw = "先思考一下……\n```json\n{\"title\":\"A\"}\n```\n以上。";
        assert_eq!(parse_step2_json(raw).unwrap().title, "A");
    }

    #[test]
    fn returns_none_on_garbage() {
        assert!(parse_step2_json("不是 JSON").is_none());
    }

    #[test]
    fn strips_reasoning_preamble_before_json() {
        assert_eq!(
            parse_step2_json("首先\n{\"title\":\"A\"}").unwrap().title,
            "A"
        );
    }

    #[test]
    fn scans_past_surrounding_prose() {
        assert_eq!(
            parse_step2_json("结论：{\"title\":\"A\"} 完毕")
                .unwrap()
                .title,
            "A"
        );
    }

    #[test]
    fn keeps_marker_inside_json() {
        // 标记出现在 JSON 内部时不得截断
        assert_eq!(
            parse_step2_json(r#"{"title":"A","decisions":[{"content":"首先确认方案"}]}"#)
                .unwrap()
                .decisions[0]
                .content,
            "首先确认方案"
        );
    }

    #[test]
    fn last_json_text_prefers_the_last_fenced_block() {
        let raw = "草稿：\n```json\n{\"title\":\"草稿\"}\n```\n正式：\n```json\n{\"title\":\"正式\"}\n```";
        assert_eq!(last_json_text(raw).unwrap(), r#"{"title":"正式"}"#);
    }

    #[test]
    fn last_json_text_scans_past_prose_and_non_json_fences() {
        let raw = "参考片段：\n```\n逐字稿块\n```\n最终答案：{\"title\":\"A\"}\n完毕。";
        assert_eq!(last_json_text(raw).unwrap(), r#"{"title":"A"}"#);
    }

    #[test]
    fn last_json_text_returns_none_without_json() {
        assert!(last_json_text("不是 JSON，也没有花括号").is_none());
    }

    #[test]
    fn detects_schema_placeholder_echo() {
        // 占位常量必须与 step2 prompt 实际使用的 schema 一致
        let schema: Value = serde_json::from_str(STEP2_JSON_SCHEMA).unwrap();
        assert_eq!(schema["title"].as_str(), Some(PLACEHOLDER_TITLE));
        assert_eq!(
            schema["decisions"][0]["content"].as_str(),
            Some(PLACEHOLDER_DECISION)
        );
        assert_eq!(schema["overview"].as_str(), Some(PLACEHOLDER_OVERVIEW));
        assert_eq!(
            schema["knowledge_points"][0]["title"].as_str(),
            Some(PLACEHOLDER_KNOWLEDGE_TITLE)
        );
        assert_eq!(
            schema["glossary"][0]["term"].as_str(),
            Some(PLACEHOLDER_TERM)
        );
        assert_eq!(schema["qa"][0]["question"].as_str(), Some(PLACEHOLDER_QUESTION));
        assert_eq!(
            schema["quiz"][0]["question"].as_str(),
            Some(PLACEHOLDER_QUIZ_QUESTION)
        );
        assert_eq!(
            schema["objectives"][0].as_str(),
            Some(PLACEHOLDER_OBJECTIVE)
        );
        assert_eq!(
            schema["assignments"][0].as_str(),
            Some(PLACEHOLDER_ASSIGNMENT)
        );

        assert!(is_schema_echo(&parse_step2_json(STEP2_JSON_SCHEMA).unwrap()));
        // 只回显新增数组占位值也算回显
        assert!(is_schema_echo(
            &parse_step2_json(r#"{"knowledge_points":[{"title":"知识点名"}]}"#).unwrap()
        ));
        // 真实知识点不得误判为回显
        assert!(!is_schema_echo(
            &parse_step2_json(r#"{"knowledge_points":[{"title":"梯度下降"}]}"#).unwrap()
        ));
        // 只回显 overview 占位值也算回显
        assert!(is_schema_echo(
            &parse_step2_json(r#"{"overview":"150-250字会议摘要：会议目的、主要结论、未决事项"}"#)
                .unwrap()
        ));
        let real = parse_step2_json(
            r#"{"title":"会议标题","decisions":[{"content":"结案"}]}"#,
        )
        .unwrap();
        assert!(!is_schema_echo(&real));
    }

    fn quiz(question: &str, answer: &str) -> QuizItem {
        QuizItem {
            question: question.to_string(),
            answer: answer.to_string(),
            explanation: String::new(),
        }
    }

    #[test]
    fn quiz_filters_empty_duplicate_and_answer_equal_question() {
        let items = vec![
            quiz("问题A", "答案A"),
            quiz("  ", "答案B"),     // 空题
            quiz("问题C", "   "),    // 空答案
            quiz("问题D", "问题D"),  // 问答相同
            quiz("问题A", "答案A2"), // 重复题目保留第一条
            quiz("问题E", "答案E"),
            quiz("问题F", "答案F"),
        ];
        let filtered = filter_quiz(items);
        assert_eq!(filtered.len(), 3);
        assert_eq!(filtered[0].question, "问题A");
        assert_eq!(filtered[0].answer, "答案A");
        assert_eq!(filtered[2].question, "问题F");
    }

    #[test]
    fn quiz_below_three_items_is_discarded() {
        let items = vec![quiz("问题A", "答案A"), quiz("问题B", "答案B")];
        assert!(filter_quiz(items).is_empty());
    }

    #[test]
    fn quiz_parse_returns_empty_on_non_json_or_non_array() {
        assert!(parse_quiz_response("不是 JSON").is_empty());
        assert!(parse_quiz_response(r#"{"quiz": []}"#).is_empty());
        // 非数组的合法 JSON 也按空处理
        assert!(parse_quiz_response(r#""文本""#).is_empty());
    }

    #[test]
    fn quiz_parse_skips_invalid_items_and_filters() {
        let raw = r#"[
            {"question": "梯度方向是？", "answer": "负梯度", "explanation": "下降最快"},
            {"question": "缺答案"},
            {"answer": "缺题目"},
            {"question": "学习率过大怎么办？", "answer": "减小学习率"},
            {"question": "正则化作用？", "answer": "抑制过拟合"}
        ]"#;
        let parsed = parse_quiz_response(raw);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].question, "梯度方向是？");
        assert_eq!(parsed[2].question, "正则化作用？");
    }

    #[test]
    fn new_structures_accept_chinese_keys() {
        // 模型常返回中文键；整项丢弃会让自测题变成 0
        let raw = r#"[
            {"题目": "梯度方向是？", "答案": "负梯度", "解析": "下降最快"},
            {"题目": "学习率过大怎么办？", "答案": "减小学习率"},
            {"题目": "正则化作用？", "答案": "抑制过拟合"}
        ]"#;
        let parsed = parse_quiz_response(raw);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].question, "梯度方向是？");
        assert_eq!(parsed[0].answer, "负梯度");
        assert_eq!(parsed[0].explanation, "下降最快");

        let point: KnowledgePoint = serde_json::from_value(serde_json::json!({
            "标题": "梯度下降",
            "定义": "沿负梯度迭代",
            "原理": "一阶优化",
            "公式": "θ=θ-η∇L",
            "例子": "线性回归",
            "常见误区": "步长过大",
            "原文": "沿负梯度走"
        }))
        .unwrap();
        assert_eq!(point.title, "梯度下降");
        assert_eq!(point.definition, "沿负梯度迭代");
        assert_eq!(point.pitfall, "步长过大");
        assert_eq!(point.quote, "沿负梯度走");

        // step2 手工解析路径同样认中文键
        let draft = parse_step2_json(
            r#"{"知识点":[{"标题":"梯度下降","定义":"沿负梯度迭代","常见误区":"步长过大"}]}"#,
        )
        .unwrap();
        assert_eq!(draft.knowledge_points[0].definition, "沿负梯度迭代");
        assert_eq!(draft.knowledge_points[0].pitfall, "步长过大");

        let qa: QaPair = serde_json::from_value(serde_json::json!({
            "问题": "学习率太大怎么办？",
            "回答": "减小学习率",
            "提问者": "学员1",
            "时间戳": "00:12:30"
        }))
        .unwrap();
        assert_eq!(qa.question, "学习率太大怎么办？");
        assert_eq!(qa.answer, "减小学习率");
        assert_eq!(qa.asker, "学员1");
        assert_eq!(qa.at, "00:12:30");

        let term: GlossaryEntry =
            serde_json::from_value(serde_json::json!({"术语": "学习率", "含义": "步长"})).unwrap();
        assert_eq!(term.term, "学习率");
        assert_eq!(term.meaning, "步长");
    }

    #[test]
    fn parses_task_array_and_wrapped_object() {
        let arr = r#"[{"task_name":"跟进进度","责任人":"许日政","参与人":"杨朋","截止日期":"本周五"}]"#;
        assert_eq!(parse_step3_json(arr).len(), 1);
        let wrapped = r#"{"tasks":[{"task_name":"A"}]}"#;
        assert_eq!(parse_step3_json(wrapped)[0].task_name, "A");
        // tasks 为 null 时回退到行动项；结束日期/help 也是合法 alias
        let fallback = parse_step3_json(
            r#"{"tasks":null,"行动项":[{"task_name":"B","结束日期":"下周一","help":"需设计支持"}]}"#,
        );
        assert_eq!(fallback[0].task_name, "B");
        assert_eq!(fallback[0].deadline, "下周一");
        assert_eq!(fallback[0].help_needed, "需设计支持");
    }
}
