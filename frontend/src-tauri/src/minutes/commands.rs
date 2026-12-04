//! 会议纪要命令 — Tauri 入口 + `meeting_minutes` 持久化。
//!
//! 对应 `assistant_bridge.py` 的文件落盘：05 纪要 / 07 质检 / 06 Excel。
//! 命令按 meeting_id 操作；模板 id 缺省时读设置 `minutesTemplate`。LLM 配置读 `customOpenAIConfig`（含 protocol）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use chrono::{Local, Utc};
use serde::Serialize;
use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tokio_util::sync::CancellationToken;

use crate::database::repositories::meeting::MeetingsRepository;
use crate::database::repositories::setting::SettingsRepository;
use crate::minutes::excel::build_workbook_bytes;
use crate::minutes::html::render_html;
use crate::minutes::llm::{MinutesDraft, TaskItem};
use crate::minutes::orchestrator::{
    run_minutes_with_progress, MinutesInput, MinutesLlm, MinutesOutput,
};
use crate::minutes::roles::infer_roles;
use crate::minutes::templates;
use crate::state::AppState;
use crate::summary::CustomOpenAIConfig;

/// 在途纪要任务，`api_cancel_minutes` 按 meeting_id 取消。
static MINUTES_CANCELLATIONS: LazyLock<Mutex<HashMap<String, CancellationToken>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 生产 LLM：统一模型配置 + reqwest 客户端 + 取消令牌。
struct ReqwestMinutesLlm {
    client: reqwest::Client,
    config: CustomOpenAIConfig,
    cancel: CancellationToken,
}

#[async_trait::async_trait]
impl MinutesLlm for ReqwestMinutesLlm {
    async fn summarize(
        &self,
        corrected_text: &str,
        template: &crate::minutes::templates::MinutesTemplate,
    ) -> Result<(MinutesDraft, Option<(u32, u32)>), String> {
        crate::minutes::llm::summarize(
            &crate::minutes::llm::LlmParams {
                client: &self.client,
                config: &self.config,
                cancel: Some(&self.cancel),
            },
            corrected_text,
            template,
        )
        .await
    }

    async fn extract_tasks(
        &self,
        corrected_text: &str,
    ) -> Result<(Vec<TaskItem>, Option<(u32, u32)>), String> {
        crate::minutes::llm::extract_tasks(
            &crate::minutes::llm::LlmParams {
                client: &self.client,
                config: &self.config,
                cancel: Some(&self.cancel),
            },
            corrected_text,
        )
        .await
    }

    async fn extract_quiz(
        &self,
        knowledge_points: &[crate::minutes::llm::KnowledgePoint],
        corrected_text: &str,
    ) -> Result<Vec<crate::minutes::llm::QuizItem>, String> {
        crate::minutes::llm::extract_quiz(
            &crate::minutes::llm::LlmParams {
                client: &self.client,
                config: &self.config,
                cancel: Some(&self.cancel),
            },
            knowledge_points,
            corrected_text,
        )
        .await
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MinutesRecord {
    pub meeting_id: String,
    /// 生成时使用的模板 id；旧纪要（迁移前）为 None。
    pub template_id: Option<String>,
    pub markdown: String,
    pub quality_markdown: String,
    pub tasks: Vec<TaskItem>,
    pub traceability_pass: bool,
    pub validation_pass: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// 生成会议纪要并写入 `meeting_minutes`。
#[tauri::command]
pub async fn api_generate_minutes<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, AppState>,
    meeting_id: String,
    template_id: Option<String>,
) -> Result<MinutesRecord, String> {
    let meeting_id = meeting_id.trim().to_string();
    if meeting_id.is_empty() {
        return Err("会议 ID 不能为空".to_string());
    }

    let pool = state.db_manager.pool();
    let meeting = MeetingsRepository::get_meeting_metadata(pool, &meeting_id)
        .await
        .map_err(|error| format!("加载会议元数据失败：{error}"))?
        .ok_or_else(|| format!("未找到会议：{meeting_id}"))?;

    let template = resolve_template(pool, template_id.as_deref()).await?;
    let transcript = load_transcript_text(pool, &meeting_id, template.id).await?;
    let config = SettingsRepository::get_custom_openai_config(pool)
        .await
        .map_err(|error| format!("读取大模型配置失败：{error}"))?
        .ok_or_else(|| "尚未配置自定义大模型，无法生成纪要".to_string())?;

    let folder = meeting.folder_path.as_deref().map(Path::new);
    let metadata = folder.map(read_meeting_metadata).unwrap_or_default();
    let project = folder
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .map(str::to_string);
    let created_at = metadata
        .created_at
        .clone()
        .unwrap_or_else(|| meeting.created_at.0.to_rfc3339());
    let source = metadata.audio_file.clone();

    // 先建令牌再建 LLM：复用同一 token，让「停止」能中断在途 HTTP 请求
    let token = CancellationToken::new();
    let llm = ReqwestMinutesLlm {
        client: reqwest::Client::new(),
        config,
        cancel: token.clone(),
    };
    // 检查与写入同一把锁内完成：并发生成时后者直接失败，避免互相顶掉取消令牌
    if !register_cancellation(&meeting_id, token.clone()) {
        return Err("该会议正在生成纪要，请稍候".to_string());
    }

    let progress = |stage: &str, percent: u32| {
        let _ = app.emit(
            "minutes-progress",
            serde_json::json!({
                "meetingId": meeting_id.as_str(),
                "stage": stage,
                "percent": percent,
            }),
        );
    };

    let result = run_minutes_with_progress(
        MinutesInput {
            text: &transcript,
            // 内嵌 OA 名单（见 minutes::roster），对齐 Python 自动加载 members.json
            members: crate::minutes::roster::member_names(),
            today: Local::now().date_naive(),
            title_hint: Some(meeting.title.as_str()),
            project: project.as_deref(),
            source: source.as_deref(),
            metadata_created_at: Some(created_at.as_str()),
            template_id: Some(template.id),
            cancel: Some(&token),
        },
        &llm,
        &progress,
    )
    .await;

    let output = match result {
        Ok(output) => output,
        Err(error) => {
            clear_cancellation(&meeting_id);
            // 用户主动取消不算失败，前端 cancel() 已把状态复位
            if !token.is_cancelled() {
                let _ = app.emit(
                    "minutes-error",
                    serde_json::json!({ "meetingId": meeting_id.as_str(), "error": error }),
                );
            }
            return Err(error);
        }
    };

    if let Some((input_tokens, output_tokens)) = output.usage {
        log::info!(
            "纪要模型用量：meeting_id={meeting_id}, input_tokens={input_tokens}, output_tokens={output_tokens}"
        );
    }

    // 取消可能落在最后检查点与落库之间：写库前再确认一次，取消则不落库、不 emit done
    if token.is_cancelled() {
        clear_cancellation(&meeting_id);
        return Err("纪要生成已取消".to_string());
    }

    let now = Utc::now().to_rfc3339();
    let saved = save_minutes_record(pool, &meeting_id, template.id, &output, &now).await;
    // 落库结束才清理令牌：写库窗口内的取消仍应返回 true，而不是无声的 false
    clear_cancellation(&meeting_id);
    saved?;

    // 落库成功后才报完成：前端收到 done 会立刻回读纪要
    let _ = app.emit(
        "minutes-progress",
        serde_json::json!({ "meetingId": meeting_id.as_str(), "stage": "done", "percent": 100 }),
    );
    log::info!("会议纪要已生成：meeting_id={meeting_id}");

    Ok(MinutesRecord {
        meeting_id,
        template_id: Some(template.id.to_string()),
        markdown: output.minutes_markdown,
        quality_markdown: output.quality_markdown,
        tasks: output.tasks,
        traceability_pass: output.traceability_pass,
        validation_pass: output.validation_pass,
        created_at: now.clone(),
        updated_at: now,
    })
}

/// 解析本次生成使用的模板：参数 > 设置里的默认模板 > `general`；未知 id 回退 `general`。
async fn resolve_template(
    pool: &SqlitePool,
    requested: Option<&str>,
) -> Result<&'static templates::MinutesTemplate, String> {
    let requested = match requested.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => id.to_string(),
        None => SettingsRepository::get_minutes_template(pool)
            .await
            .map_err(|error| format!("读取默认纪要模板失败：{error}"))?
            .unwrap_or_else(|| templates::DEFAULT_ID.to_string()),
    };
    Ok(templates::find(&requested))
}

/// 写入（或覆盖）一条纪要；`template_id` 记录本次生成所用模板。
async fn save_minutes_record(
    pool: &SqlitePool,
    meeting_id: &str,
    template_id: &str,
    output: &MinutesOutput,
    now: &str,
) -> Result<(), String> {
    let tasks_json =
        serde_json::to_string(&output.tasks).map_err(|error| format!("序列化行动项失败：{error}"))?;
    sqlx::query(
        "INSERT INTO meeting_minutes
            (meeting_id, template_id, markdown, quality_markdown, tasks_json, traceability_pass, validation_pass, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(meeting_id) DO UPDATE SET
            template_id = excluded.template_id,
            markdown = excluded.markdown,
            quality_markdown = excluded.quality_markdown,
            tasks_json = excluded.tasks_json,
            traceability_pass = excluded.traceability_pass,
            validation_pass = excluded.validation_pass,
            updated_at = excluded.updated_at",
    )
    .bind(meeting_id)
    .bind(template_id)
    .bind(&output.minutes_markdown)
    .bind(&output.quality_markdown)
    .bind(&tasks_json)
    .bind(output.traceability_pass)
    .bind(output.validation_pass)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .map_err(|error| format!("保存会议纪要失败：{error}"))?;
    Ok(())
}

/// 读回已生成的纪要；未生成时返回 None。
#[tauri::command]
pub async fn api_get_minutes<R: Runtime>(
    _app: AppHandle<R>,
    state: tauri::State<'_, AppState>,
    meeting_id: String,
) -> Result<Option<MinutesRecord>, String> {
    load_minutes_record(state.db_manager.pool(), &meeting_id).await
}

/// 读回已存纪要；`template_id` 为 NULL（旧纪要）时返回 None。
async fn load_minutes_record(
    pool: &SqlitePool,
    meeting_id: &str,
) -> Result<Option<MinutesRecord>, String> {
    let row = sqlx::query_as::<
        _,
        (
            String,
            String,
            String,
            bool,
            bool,
            String,
            String,
            Option<String>,
        ),
    >(
        "SELECT markdown, quality_markdown, tasks_json, traceability_pass, validation_pass, created_at, updated_at, template_id
         FROM meeting_minutes WHERE meeting_id = ?",
    )
    .bind(meeting_id)
    .fetch_optional(pool)
    .await
    .map_err(|error| format!("读取会议纪要失败：{error}"))?;

    let Some((markdown, quality_markdown, tasks_json, traceability_pass, validation_pass, created_at, updated_at, template_id)) = row else {
        return Ok(None);
    };
    // 行动项损坏时降级为空数组，不能连带隐藏完好的 markdown
    let tasks: Vec<TaskItem> = serde_json::from_str(&tasks_json).unwrap_or_else(|error| {
        log::warn!("会议纪要行动项解析失败，按空处理：meeting_id={meeting_id}, error={error}");
        Vec::new()
    });

    Ok(Some(MinutesRecord {
        meeting_id: meeting_id.to_string(),
        template_id,
        markdown,
        quality_markdown,
        tasks,
        traceability_pass,
        validation_pass,
        created_at,
        updated_at,
    }))
}

/// 模板下拉项；字段名本身就是单字，camelCase 后无变化。
#[derive(Debug, Serialize)]
pub struct TemplateMeta {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// 列出可用纪要模板。
#[tauri::command]
pub fn api_list_minutes_templates() -> Vec<TemplateMeta> {
    templates::all()
        .iter()
        .map(|template| TemplateMeta {
            id: template.id.to_string(),
            name: template.name.to_string(),
            description: template.description.to_string(),
        })
        .collect()
}

/// 默认纪要模板 id；未设置或已失效时返回 `general`。
#[tauri::command]
pub async fn api_get_default_minutes_template(
    state: tauri::State<'_, AppState>,
) -> Result<String, String> {
    let stored = SettingsRepository::get_minutes_template(state.db_manager.pool())
        .await
        .map_err(|error| format!("读取默认纪要模板失败：{error}"))?;
    Ok(stored
        .map(|id| templates::find(&id).id.to_string())
        .unwrap_or_else(|| templates::DEFAULT_ID.to_string()))
}

/// 设置默认纪要模板；未知 id 直接报错，避免把拼写错误写进设置。
#[tauri::command]
pub async fn api_set_default_minutes_template(
    state: tauri::State<'_, AppState>,
    template_id: String,
) -> Result<(), String> {
    ensure_known_template(&template_id)?;
    SettingsRepository::save_minutes_template(state.db_manager.pool(), &template_id)
        .await
        .map_err(|error| format!("保存默认纪要模板失败：{error}"))
}

fn ensure_known_template(template_id: &str) -> Result<(), String> {
    templates::all()
        .iter()
        .any(|template| template.id == template_id)
        .then_some(())
        .ok_or_else(|| format!("未知的纪要模板：{template_id}"))
}

/// 取消在途的纪要生成；返回是否确有任务被取消。
#[tauri::command]
pub async fn api_cancel_minutes(meeting_id: String) -> Result<bool, String> {
    let token = MINUTES_CANCELLATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&meeting_id)
        .cloned();
    match token {
        Some(token) => {
            token.cancel();
            log::info!("会议纪要已请求取消：meeting_id={meeting_id}");
            Ok(true)
        }
        None => Ok(false),
    }
}

/// 把已存纪要的行动项导出为 xlsx，写入 `<app data>/exports/<meeting_id>.xlsx`。
#[tauri::command]
pub async fn api_export_minutes_excel<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, AppState>,
    meeting_id: String,
) -> Result<String, String> {
    validate_export_id(&meeting_id)?;

    let tasks_json: Option<String> = sqlx::query_scalar(
        "SELECT tasks_json FROM meeting_minutes WHERE meeting_id = ?",
    )
    .bind(&meeting_id)
    .fetch_optional(state.db_manager.pool())
    .await
    .map_err(|error| format!("读取会议纪要失败：{error}"))?;
    let tasks_json = tasks_json.ok_or_else(|| "该会议还没有生成纪要，无法导出".to_string())?;
    let tasks: Vec<TaskItem> = serde_json::from_str(&tasks_json)
        .map_err(|error| format!("纪要行动项数据损坏：{error}"))?;

    let bytes = build_workbook_bytes(&tasks, Local::now().date_naive())?;
    let export_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("获取应用数据目录失败：{error}"))?
        .join("exports");
    std::fs::create_dir_all(&export_dir)
        .map_err(|error| format!("创建导出目录失败：{error}"))?;
    let path = export_dir.join(format!("{meeting_id}.xlsx"));
    std::fs::write(&path, bytes).map_err(|error| format!("写入 Excel 文件失败：{error}"))?;

    log::info!("会议纪要 Excel 已导出：meeting_id={meeting_id}");
    Ok(path.to_string_lossy().to_string())
}

/// 把已存纪要 markdown 原样导出到 `<app data>/exports/<meeting_id>.md`。
#[tauri::command]
pub async fn api_export_minutes_markdown<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, AppState>,
    meeting_id: String,
) -> Result<String, String> {
    validate_export_id(&meeting_id)?;

    let export_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("获取应用数据目录失败：{error}"))?
        .join("exports");
    let path = write_minutes_markdown(state.db_manager.pool(), &export_dir, &meeting_id).await?;

    log::info!("会议纪要 Markdown 已导出：meeting_id={meeting_id}");
    Ok(path.to_string_lossy().to_string())
}

/// 把已存纪要渲染为自包含 HTML，写入 `<app data>/exports/<meeting_id>.html`。
#[tauri::command]
pub async fn api_export_minutes_html<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, AppState>,
    meeting_id: String,
) -> Result<String, String> {
    validate_export_id(&meeting_id)?;
    let markdown = load_minutes_markdown(state.db_manager.pool(), &meeting_id).await?;

    let export_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("获取应用数据目录失败：{error}"))?
        .join("exports");
    std::fs::create_dir_all(&export_dir).map_err(|error| format!("创建导出目录失败：{error}"))?;
    let path = export_dir.join(format!("{meeting_id}.html"));
    // 纯 UTF-8，无 BOM
    std::fs::write(&path, render_html(&markdown))
        .map_err(|error| format!("写入 HTML 文件失败：{error}"))?;

    log::info!("会议纪要 HTML 已导出：meeting_id={meeting_id}");
    Ok(path.to_string_lossy().to_string())
}

/// 返回渲染后的 HTML 供应用内预览（不落盘）。
#[tauri::command]
pub async fn api_get_minutes_html(
    state: tauri::State<'_, AppState>,
    meeting_id: String,
) -> Result<String, String> {
    validate_export_id(&meeting_id)?;
    let markdown = load_minutes_markdown(state.db_manager.pool(), &meeting_id).await?;
    Ok(render_html(&markdown))
}

/// 读 `meeting_minutes.markdown`；无记录时报「该会议还没有会议纪要」。
async fn load_minutes_markdown(pool: &SqlitePool, meeting_id: &str) -> Result<String, String> {
    let markdown: Option<String> =
        sqlx::query_scalar("SELECT markdown FROM meeting_minutes WHERE meeting_id = ?")
            .bind(meeting_id)
            .fetch_optional(pool)
            .await
            .map_err(|error| format!("读取会议纪要失败：{error}"))?;
    markdown.ok_or_else(|| "该会议还没有会议纪要".to_string())
}

/// 从 `meeting_minutes` 读 markdown 写入导出目录；UTF-8 无 BOM，末尾保证一个换行。
async fn write_minutes_markdown(
    pool: &SqlitePool,
    export_dir: &Path,
    meeting_id: &str,
) -> Result<PathBuf, String> {
    let markdown = load_minutes_markdown(pool, meeting_id).await?;

    std::fs::create_dir_all(export_dir).map_err(|error| format!("创建导出目录失败：{error}"))?;
    let path = export_dir.join(format!("{meeting_id}.md"));
    let content = if markdown.ends_with('\n') {
        markdown
    } else {
        format!("{markdown}\n")
    };
    std::fs::write(&path, content).map_err(|error| format!("写入 Markdown 文件失败：{error}"))?;
    Ok(path)
}

/// 导出文件名只允许安全字符，防止路径穿越。
///
/// `Path::file_name` 要求 id 本身就是单个文件名：拦掉 `a/b`、`..`、`.`，
/// 以及 Windows 盘符相对路径 `C:evil.xlsx`（`file_name` 只返回 `evil.xlsx`）。
/// 额外显式拒绝 `\` 与 `:`：Unix 上反斜杠不是分隔符，盘符前缀在 Windows 上最危险。
fn validate_export_id(meeting_id: &str) -> Result<(), String> {
    let is_plain_file_name =
        Path::new(meeting_id).file_name().and_then(|name| name.to_str()) == Some(meeting_id);
    if meeting_id.trim().is_empty()
        || meeting_id.contains(':')
        || meeting_id.contains('\\')
        || !is_plain_file_name
    {
        return Err("会议 ID 无效，无法导出".to_string());
    }
    Ok(())
}

/// 一行逐字稿：`[MM:SS] 姓名：内容`；无显示名时用角色名（培训模板）或 `说话人 N`，无 speaker 时只有内容。
fn compose_line(
    stamp: &str,
    speaker: Option<(&str, Option<&str>)>,
    role: Option<&str>,
    text: &str,
) -> String {
    let speaker = match speaker {
        Some((_, Some(name))) if !name.trim().is_empty() => format!("{}：", name.trim()),
        Some((label, _)) if !label.trim().is_empty() => match role {
            Some(role) => format!("{role}："),
            None => {
                let index = label
                    .trim()
                    .strip_prefix("SPEAKER_")
                    .and_then(|n| n.parse::<usize>().ok())
                    .unwrap_or(0);
                format!("说话人 {}：", index + 1)
            }
        },
        _ => String::new(),
    };
    format!("{stamp} {speaker}{text}")
}

/// 培训模板的角色映射：按累计发言时长把说话人标签归并为讲师/学员/其他。
///
/// `ORDER BY MIN(rowid)` 保证并列时长按首次出现顺序，角色分配稳定。
async fn load_speaker_roles(
    pool: &SqlitePool,
    meeting_id: &str,
) -> Result<HashMap<String, String>, String> {
    let rows = sqlx::query_as::<_, (String, f64)>(
        "SELECT speaker, SUM(COALESCE(audio_end_time, 0) - COALESCE(audio_start_time, 0))
         FROM transcripts
         WHERE meeting_id = ? AND speaker IS NOT NULL
         GROUP BY speaker
         ORDER BY MIN(rowid)",
    )
    .bind(meeting_id)
    .fetch_all(pool)
    .await
    .map_err(|error| format!("读取说话人发言时长失败：{error}"))?;
    Ok(infer_roles(&rows))
}

/// 逐字稿按录音顺序拼接；空则视为不可生成。
///
/// 格式对齐旧摘要管线（已删除）的 `buildSummaryTranscriptPayload`：
/// 秒数取 `audio_start_time` 向下取整，缺失时退回 `timestamp` 列。
/// 培训模板把 `说话人 N` 换成角色名（讲师/学员N/其他），其他模板保持原样。
async fn load_transcript_text(
    pool: &SqlitePool,
    meeting_id: &str,
    template_id: &str,
) -> Result<String, String> {
    let roles = if template_id == templates::TRAINING_ID {
        load_speaker_roles(pool, meeting_id).await?
    } else {
        HashMap::new()
    };

    let segments = sqlx::query_as::<_, (String, Option<f64>, String, Option<String>, Option<String>)>(
        "SELECT t.transcript, t.audio_start_time, t.timestamp, t.speaker, s.display_name
         FROM transcripts t
         LEFT JOIN meeting_speakers s ON s.meeting_id = t.meeting_id AND s.label = t.speaker
         WHERE t.meeting_id = ?
         ORDER BY COALESCE(t.audio_start_time, 0) ASC, t.rowid ASC",
    )
    .bind(meeting_id)
    .fetch_all(pool)
    .await
    .map_err(|error| format!("读取逐字稿失败：{error}"))?;

    let text = segments
        .into_iter()
        .filter_map(|(segment, start, timestamp, speaker, display_name)| {
            let segment = segment.trim();
            if segment.is_empty() {
                return None;
            }
            let stamp = match start {
                Some(seconds) => {
                    let total = seconds.max(0.0).floor() as u64;
                    format!("[{:02}:{:02}]", total / 60, total % 60)
                }
                None => timestamp,
            };
            let role = speaker
                .as_deref()
                .and_then(|label| roles.get(label))
                .map(String::as_str);
            let speaker = speaker
                .as_deref()
                .map(|label| (label, display_name.as_deref()));
            Some(compose_line(&stamp, speaker, role, segment))
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        return Err("该会议还没有逐字稿，无法生成纪要".to_string());
    }
    Ok(text)
}

#[derive(Default)]
struct MeetingMetadata {
    created_at: Option<String>,
    audio_file: Option<String>,
}

/// 读 meeting 目录的 metadata.json（缺失或损坏都按空处理）。
fn read_meeting_metadata(folder: &Path) -> MeetingMetadata {
    let Ok(raw) = std::fs::read_to_string(folder.join("metadata.json")) else {
        return MeetingMetadata::default();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return MeetingMetadata::default();
    };
    let read = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    MeetingMetadata {
        created_at: read("created_at"),
        audio_file: read("audio_file"),
    }
}

/// 注册取消令牌；该会议已有在途任务时返回 false（不覆盖已有令牌）。
fn register_cancellation(meeting_id: &str, token: CancellationToken) -> bool {
    let mut registry = MINUTES_CANCELLATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if registry.contains_key(meeting_id) {
        return false;
    }
    registry.insert(meeting_id.to_string(), token);
    true
}

fn clear_cancellation(meeting_id: &str) {
    MINUTES_CANCELLATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(meeting_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_line_attributes_speaker() {
        assert_eq!(
            compose_line("[01:05]", Some(("SPEAKER_00", Some("曹磊"))), None, "确认预算"),
            "[01:05] 曹磊：确认预算"
        );
        assert_eq!(
            compose_line("[01:05]", Some(("SPEAKER_01", None)), None, "确认预算"),
            "[01:05] 说话人 2：确认预算"
        );
        assert_eq!(
            compose_line("[01:05]", None, None, "确认预算"),
            "[01:05] 确认预算"
        );
    }

    #[test]
    fn compose_line_prefers_role_over_speaker_index() {
        assert_eq!(
            compose_line("[01:05]", Some(("SPEAKER_01", None)), Some("学员1"), "确认预算"),
            "[01:05] 学员1：确认预算"
        );
    }

    #[test]
    fn compose_line_treats_blank_speaker_as_absent() {
        assert_eq!(
            compose_line("[01:05]", Some(("SPEAKER_00", Some("  "))), None, "确认预算"),
            "[01:05] 说话人 1：确认预算"
        );
        assert_eq!(
            compose_line("[01:05]", Some(("", None)), None, "确认预算"),
            "[01:05] 确认预算"
        );
        assert_eq!(
            compose_line("[01:05]", Some(("   ", Some(""))), None, "确认预算"),
            "[01:05] 确认预算"
        );
    }

    async fn transcript_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE transcripts (
                id TEXT PRIMARY KEY,
                meeting_id TEXT NOT NULL,
                transcript TEXT NOT NULL,
                timestamp TEXT NOT NULL,
                audio_start_time REAL,
                audio_end_time REAL,
                speaker TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE meeting_speakers (
                meeting_id TEXT NOT NULL,
                label TEXT NOT NULL,
                display_name TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (meeting_id, label)
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (id, start, end, speaker, transcript) in [
            ("t1", 0.0, 100.0, "SPEAKER_00", "课程开始"),
            ("t2", 100.0, 110.0, "SPEAKER_01", "我有一个问题"),
        ] {
            sqlx::query(
                "INSERT INTO transcripts
                    (id, meeting_id, transcript, timestamp, audio_start_time, audio_end_time, speaker)
                 VALUES (?, 'meeting-a', ?, '00:00', ?, ?, ?)",
            )
            .bind(id)
            .bind(transcript)
            .bind(start)
            .bind(end)
            .bind(speaker)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool
    }

    #[tokio::test]
    async fn training_transcript_uses_roles() {
        let pool = transcript_pool().await;
        let text = load_transcript_text(&pool, "meeting-a", templates::TRAINING_ID)
            .await
            .unwrap();
        assert!(text.contains("讲师：课程开始"), "{text}");
        assert!(text.contains("学员1：我有一个问题"), "{text}");
        assert!(!text.contains("说话人"), "{text}");
    }

    #[tokio::test]
    async fn general_transcript_keeps_speaker_labels() {
        let pool = transcript_pool().await;
        let text = load_transcript_text(&pool, "meeting-a", templates::DEFAULT_ID)
            .await
            .unwrap();
        assert!(text.contains("说话人 1：课程开始"), "{text}");
        assert!(text.contains("说话人 2：我有一个问题"), "{text}");
    }

    #[test]
    fn rejects_unsafe_export_ids() {
        for id in [
            "",
            " ",
            ".",
            "..",
            "../x",
            "a/b",
            "a\\b",
            "C:evil.xlsx",
            "C:\\evil.xlsx",
            ":evil",
        ] {
            assert!(validate_export_id(id).is_err(), "应拒绝 {id}");
        }
        assert!(validate_export_id("meeting-abc").is_ok());
        assert!(validate_export_id("0f8c-2b1e_4a7d").is_ok());
    }

    async fn minutes_pool(markdown: Option<&str>) -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE meeting_minutes (
                meeting_id TEXT PRIMARY KEY,
                template_id TEXT,
                markdown TEXT NOT NULL,
                quality_markdown TEXT NOT NULL,
                tasks_json TEXT NOT NULL,
                traceability_pass INTEGER NOT NULL,
                validation_pass INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        if let Some(markdown) = markdown {
            sqlx::query(
                "INSERT INTO meeting_minutes
                    (meeting_id, markdown, quality_markdown, tasks_json, traceability_pass, validation_pass, created_at, updated_at)
                 VALUES ('meeting-a', ?, '', '[]', 1, 1, 'now', 'now')",
            )
            .bind(markdown)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool
    }

    async fn settings_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE settings (
                id TEXT PRIMARY KEY,
                provider TEXT NOT NULL,
                model TEXT NOT NULL,
                whisperModel TEXT NOT NULL,
                minutesTemplate TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    fn output() -> MinutesOutput {
        MinutesOutput {
            title: "会议纪要".to_string(),
            meeting_date: "2026-11-27".to_string(),
            minutes_markdown: "## 会议摘要\n\n内容".to_string(),
            quality_markdown: "## 质检".to_string(),
            excel_bytes: Vec::new(),
            tasks: Vec::new(),
            traceability_pass: true,
            validation_pass: true,
            usage: None,
        }
    }

    #[tokio::test]
    async fn unknown_template_falls_back_to_general_and_is_saved() {
        let pool = minutes_pool(None).await;
        let template = resolve_template(&pool, Some("不存在")).await.unwrap();
        assert_eq!(template.id, templates::DEFAULT_ID);

        save_minutes_record(&pool, "meeting-a", template.id, &output(), "now")
            .await
            .unwrap();
        let record = load_minutes_record(&pool, "meeting-a").await.unwrap().unwrap();
        assert_eq!(record.template_id.as_deref(), Some("general"));
    }

    #[tokio::test]
    async fn default_template_used_when_argument_missing() {
        let pool = settings_pool().await;
        assert_eq!(resolve_template(&pool, None).await.unwrap().id, "general");

        SettingsRepository::save_minutes_template(&pool, "retro").await.unwrap();
        assert_eq!(resolve_template(&pool, None).await.unwrap().id, "retro");
        // 显式参数优先于默认设置
        assert_eq!(resolve_template(&pool, Some("client")).await.unwrap().id, "client");
    }

    #[tokio::test]
    async fn default_minutes_template_round_trips() {
        let pool = settings_pool().await;
        assert_eq!(SettingsRepository::get_minutes_template(&pool).await.unwrap(), None);

        SettingsRepository::save_minutes_template(&pool, "review").await.unwrap();
        assert_eq!(
            SettingsRepository::get_minutes_template(&pool).await.unwrap().as_deref(),
            Some("review")
        );
        SettingsRepository::save_minutes_template(&pool, "standup").await.unwrap();
        assert_eq!(
            SettingsRepository::get_minutes_template(&pool).await.unwrap().as_deref(),
            Some("standup")
        );
    }

    #[tokio::test]
    async fn generated_minutes_return_template_id() {
        let pool = minutes_pool(None).await;
        let template = resolve_template(&pool, Some("review")).await.unwrap();
        save_minutes_record(&pool, "meeting-a", template.id, &output(), "now")
            .await
            .unwrap();

        let record = load_minutes_record(&pool, "meeting-a").await.unwrap().unwrap();
        assert_eq!(record.template_id.as_deref(), Some("review"));
        assert_eq!(record.markdown, "## 会议摘要\n\n内容");
    }

    #[tokio::test]
    async fn legacy_minutes_without_template_id_read_as_none() {
        let pool = minutes_pool(None).await;
        sqlx::query(
            "INSERT INTO meeting_minutes
                (meeting_id, markdown, quality_markdown, tasks_json, traceability_pass, validation_pass, created_at, updated_at)
             VALUES ('meeting-a', '# 旧纪要', '', '[]', 1, 1, 'now', 'now')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let record = load_minutes_record(&pool, "meeting-a").await.unwrap().unwrap();
        assert_eq!(record.template_id, None);
    }

    #[test]
    fn rejects_unknown_default_template() {
        assert!(ensure_known_template("不存在").is_err());
        for template in templates::all() {
            assert!(ensure_known_template(template.id).is_ok());
        }
    }

    #[tokio::test]
    async fn writes_minutes_markdown_verbatim_with_trailing_newline() {
        let dir = tempfile::tempdir().unwrap();
        let export_dir = dir.path().join("exports");
        let source = "---\ntype: 会议纪要\n---\n\n## 决策事项\n\n- 决策-01：确认预算";
        let pool = minutes_pool(Some(source)).await;

        let path = write_minutes_markdown(&pool, &export_dir, "meeting-a")
            .await
            .unwrap();

        assert_eq!(path, export_dir.join("meeting-a.md"));
        let written = std::fs::read_to_string(&path).unwrap();
        assert_eq!(written, format!("{source}\n"));
        assert!(!written.starts_with('\u{feff}'), "不应带 BOM");
    }

    #[tokio::test]
    async fn rejects_markdown_export_without_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let pool = minutes_pool(None).await;

        let error = write_minutes_markdown(&pool, dir.path(), "meeting-a")
            .await
            .unwrap_err();

        assert_eq!(error, "该会议还没有会议纪要");
    }

    #[test]
    fn cancellation_registry_round_trips() {
        let token = CancellationToken::new();
        assert!(register_cancellation("meeting-test", token.clone()));
        // 同一会议第二次注册必须失败且不覆盖原令牌
        let second = CancellationToken::new();
        assert!(!register_cancellation("meeting-test", second.clone()));
        assert!(!second.is_cancelled());
        assert!(!token.is_cancelled());
        let found = MINUTES_CANCELLATIONS
            .lock()
            .unwrap()
            .get("meeting-test")
            .cloned();
        assert!(found.is_some());
        found.unwrap().cancel();
        assert!(token.is_cancelled());
        clear_cancellation("meeting-test");
        assert!(!MINUTES_CANCELLATIONS.lock().unwrap().contains_key("meeting-test"));
    }
}
