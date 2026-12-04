//! 培训模板的角色推断：把「说话人 N」合并为讲师/学员/其他，避免几十个标签干扰 LLM。
//!
//! 只影响喂给模型的逐字稿文本；说话人分离与 UI 标签保持原样。

use std::collections::HashMap;

/// 容忍分离器把同一主讲拆成多簇：达到最大者 60% 的都算讲师（可多个）。
/// 0.6 是经验值：真实培训中主讲两簇为 65%，发言很多的学员约 51%，可据此分开。
const LECTURER_RATIO: f64 = 0.6;

/// 按累计发言时长推断角色：达到最大者 60% 的均为讲师，其余前 5 名=学员1..5，余下=其他。
///
/// `rows` 为 `(speaker, 累计秒数)`，可含重复 speaker（先聚合）；时长并列时按出现顺序。
/// 时长为 0 或负数的说话人也映射为「其他」。
pub fn infer_roles(rows: &[(String, f64)]) -> HashMap<String, String> {
    let mut order: Vec<String> = Vec::new();
    let mut totals: HashMap<String, f64> = HashMap::new();
    for (speaker, seconds) in rows {
        totals.entry(speaker.clone()).or_insert_with(|| {
            order.push(speaker.clone());
            0.0
        });
        *totals.get_mut(speaker).expect("entry 刚插入") += seconds;
    }

    // 稳定排序：时长并列时保留首次出现顺序
    let mut ranked: Vec<(String, f64)> = order
        .iter()
        .filter(|speaker| totals[*speaker] > 0.0)
        .map(|speaker| (speaker.clone(), totals[speaker]))
        .collect();
    ranked.sort_by(|left, right| right.1.total_cmp(&left.1));

    let lecturer_floor = ranked
        .first()
        .map_or(0.0, |(_, seconds)| *seconds * LECTURER_RATIO);

    let mut roles: HashMap<String, String> = order
        .into_iter()
        .map(|speaker| (speaker, "其他".to_string()))
        .collect();
    let mut student_index = 0;
    for (speaker, seconds) in ranked {
        let role = if seconds >= lecturer_floor {
            "讲师".to_string()
        } else if student_index < 5 {
            student_index += 1;
            format!("学员{student_index}")
        } else {
            break;
        };
        roles.insert(speaker, role);
    }
    roles
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_yields_empty_map() {
        assert!(infer_roles(&[]).is_empty());
    }

    #[test]
    fn two_speakers_become_lecturer_and_student_one() {
        let roles = infer_roles(&[
            ("SPEAKER_00".to_string(), 120.0),
            ("SPEAKER_01".to_string(), 30.0),
        ]);
        assert_eq!(roles["SPEAKER_00"], "讲师");
        assert_eq!(roles["SPEAKER_01"], "学员1");
    }

    #[test]
    fn forty_five_speakers_collapse_to_eight_labels() {
        let mut rows = vec![
            ("SPEAKER_00".to_string(), 5000.0),
            ("SPEAKER_01".to_string(), 2000.0),
        ];
        for index in 2..45 {
            rows.push((format!("SPEAKER_{index:02}"), 10.0));
        }
        let roles = infer_roles(&rows);
        assert_eq!(roles["SPEAKER_00"], "讲师");
        assert_eq!(roles["SPEAKER_01"], "学员1");
        for index in 2..6 {
            assert_eq!(
                roles[&format!("SPEAKER_{index:02}")],
                format!("学员{index}")
            );
        }
        for index in 6..45 {
            assert_eq!(roles[&format!("SPEAKER_{index:02}")], "其他");
        }
    }

    #[test]
    fn split_lecturer_clusters_are_all_lecturers() {
        // 真实培训：主讲被拆成两簇（1610s 与 1045s，占最大者 65%）
        let roles = infer_roles(&[
            ("SPEAKER_00".to_string(), 1610.0),
            ("SPEAKER_14".to_string(), 1045.0),
            ("SPEAKER_01".to_string(), 824.0),
            ("SPEAKER_02".to_string(), 10.0),
        ]);
        assert_eq!(roles["SPEAKER_00"], "讲师");
        assert_eq!(roles["SPEAKER_14"], "讲师");
        // 824/1610 ≈ 51.2%，是发言很多的学员而非主讲簇
        assert_eq!(roles["SPEAKER_01"], "学员1");
        assert_eq!(roles["SPEAKER_02"], "学员2");
    }

    #[test]
    fn single_dominant_speaker_is_the_only_lecturer() {
        let roles = infer_roles(&[
            ("SPEAKER_00".to_string(), 5000.0),
            ("SPEAKER_01".to_string(), 100.0),
        ]);
        assert_eq!(roles["SPEAKER_00"], "讲师");
        assert_eq!(roles["SPEAKER_01"], "学员1");
    }

    #[test]
    fn exactly_sixty_percent_of_max_is_lecturer() {
        let roles = infer_roles(&[
            ("SPEAKER_00".to_string(), 5000.0),
            ("SPEAKER_01".to_string(), 3000.0),
        ]);
        assert_eq!(roles["SPEAKER_00"], "讲师");
        assert_eq!(roles["SPEAKER_01"], "讲师");
    }

    #[test]
    fn fifty_nine_percent_of_max_is_student() {
        let roles = infer_roles(&[
            ("SPEAKER_00".to_string(), 5000.0),
            ("SPEAKER_01".to_string(), 2950.0),
        ]);
        assert_eq!(roles["SPEAKER_00"], "讲师");
        assert_eq!(roles["SPEAKER_01"], "学员1");
    }

    #[test]
    fn duplicate_rows_aggregate_before_ranking() {
        let roles = infer_roles(&[
            ("SPEAKER_00".to_string(), 3.0),
            ("SPEAKER_01".to_string(), 2.0),
            ("SPEAKER_00".to_string(), 2.0),
        ]);
        assert_eq!(roles["SPEAKER_00"], "讲师");
        assert_eq!(roles["SPEAKER_01"], "学员1");
    }

    #[test]
    fn non_positive_durations_are_other() {
        let roles = infer_roles(&[
            ("A".to_string(), 0.0),
            ("B".to_string(), -1.0),
            ("C".to_string(), 5.0),
        ]);
        assert_eq!(roles["C"], "讲师");
        assert_eq!(roles["A"], "其他");
        assert_eq!(roles["B"], "其他");
    }
}
