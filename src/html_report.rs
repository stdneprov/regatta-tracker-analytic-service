use anyhow::Result;
use polars::prelude::*;
use std::fs;
use std::path::Path;

#[derive(Clone)]
pub struct ManeuverBlock {
    pub id: u32,
    pub image_path: String,
    pub maneuver_type: String,
    pub score: f64,
    pub errors: Vec<String>,
    pub analysis: String,
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();

    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

fn recommendation_for_error(error: &str) -> &'static str {
    match error {
        "stalled_tack" =>
            "Недостаток скорости. Увеличьте скорость перед поворотом.",
        "overshoot" =>
            "Перекрут руля на выходе. Начинайте выравнивание курса раньше.",
        "sail_tangle" =>
            "Проблемы с проводкой шкотов. Следите за чистотой работы с парусами.",
        "late_trim" =>
            "Поздняя настройка парусов. Работайте со шкотовыми сразу после поворота.",
        _ => "Рекомендуется проанализировать выполнение манёвра.",
    }
}

fn translate_for_error(error: &str) -> &'static str {
    match error {
        "stalled_tack" =>
            "потеря хода",
        "overshoot" =>
            "перекрут яхты",
        "sail_tangle" =>
            "запутывание паруса",
        "late_trim" =>
            "поздняя перетяжка шкотов",
        _ => "неизвестная ошибка",
    }
}

fn build_recommendations(errors: &[String]) -> Vec<String> {
    errors
        .iter()
        .map(|e| recommendation_for_error(e).to_string())
        .collect()
}

fn maneuver_type_ru(t: &str) -> &'static str {
    match t {
        "tack" => "Оверштаг",
        "gybe" => "Фордевинд",
        _ => "Неизвестно",
    }
}

pub fn generate_report_from_dataframes(
    maneuvers_df: &DataFrame,
    summary_df: &DataFrame,
    output_dir: &Path,
) -> Result<()> {
    fs::create_dir_all(output_dir)?;

    let track_img = Path::new("full_track.png");

    let maneuver_ids = unique_maneuver_ids(maneuvers_df)?;

    let mut blocks: Vec<ManeuverBlock> = Vec::new();

    for id in maneuver_ids {
        let analysis_df = maneuvers_df
            .clone()
            .lazy()
            .filter(col("maneuver_id").eq(lit(id)))
            .collect()?;

        if analysis_df.height() == 0 {
            continue;
        }

        let block = build_maneuver_block(
            id,
            &analysis_df,
        )?;

        blocks.push(block);
    }

    let summary = build_summary(summary_df)?;

    let html = build_html(
        track_img.to_str().unwrap(),
        &blocks,
        &summary,
    );

    let html_path = output_dir.join("report.html");
    fs::write(html_path, html)?;

    Ok(())
}

fn build_maneuver_block(
    id: u32,
    analysis_df: &DataFrame,
) -> Result<ManeuverBlock> {

    let img_path = Path::new(& format!("maneuver_{}.png", id))
        .to_string_lossy()
        .to_string();


    let maneuver_type = analysis_df
        .column("maneuver_type")?
        .str()?
        .get(0)
        .unwrap_or("unknown")
        .to_string();

    let score = analysis_df
        .column("score")?
        .f64()?
        .get(0)
        .unwrap_or(0.0);

    let errors_str = analysis_df
        .column("error_codes")?
        .str()?
        .get(0)
        .unwrap_or("");

    let errors: Vec<String> = if errors_str.is_empty() {
        vec![]
    } else {
        errors_str.split(';').map(|s| s.to_string()).collect()
    };

    let analysis = format!(
        "Манёвр {} выполнен с оценкой {:.1}.",
        maneuver_type_ru(&maneuver_type),
        score
    );

    Ok(ManeuverBlock {
        id,
        image_path: img_path,
        maneuver_type: maneuver_type.to_string(),
        score,
        errors,
        analysis,
    })
}

pub fn build_summary(summary_df: &DataFrame)
    -> Result<(u32, u32, u32, f64, f64, f64, f64, Vec<String>, Vec<String>)>
{
    let get_f64 = |name: &str| -> f64 {
        summary_df
            .column(name)
            .ok()
            .and_then(|s| s.f64().ok())
            .and_then(|ca| ca.get(0))
            .unwrap_or(0.0)
    };

    let lost_on_maneuvers = get_f64("lost_on_maneuvers");
    let tacks = summary_df
        .column("tacks")?
        .u32()?
        .get(0)
        .unwrap_or(0);

    let gybes = summary_df
        .column("gybes")?
        .u32()?
        .get(0)
        .unwrap_or(0);

    let tack_score = summary_df
        .column("tack_score")?
        .f64()?
        .get(0);

    let gybe_score = summary_df
        .column("gybe_score")?
        .f64()?
        .get(0);

    let maneuvers_score = summary_df
        .column("maneuvers_score")?
        .f64()?
        .get(0);

    let mut tack_errors: Vec<String> = summary_df
        .column("tack_errors")?
        .str()?
        .get(0)
        .unwrap_or("")
        .split(';')
        .filter(|e| !e.is_empty())
        .map(|s| s.to_string())
        .collect();

    let mut gybe_errors: Vec<String> = summary_df
        .column("gybe_errors")?
        .str()?
        .get(0)
        .unwrap_or("")
        .split(';')
        .filter(|e| !e.is_empty())
        .map(|s| s.to_string())
        .collect();

    
    tack_errors.sort();
    tack_errors.dedup();

    gybe_errors.sort();
    gybe_errors.dedup();

    let total_maneuvers = tacks + gybes;


    Ok((
        total_maneuvers,
        gybes,
        tacks,
        maneuvers_score.unwrap(),
        gybe_score.unwrap(),
        tack_score.unwrap(),
        lost_on_maneuvers,
        gybe_errors,
        tack_errors,
    ))
}

fn build_html(
    track_img: &str,
    maneuvers: &[ManeuverBlock],
    summary: &(u32, u32, u32, f64, f64, f64, f64, Vec<String>, Vec<String>),
) -> String {
    let (total_maneuvers,
        gybes,
        tacks,
        maneuvers_score,
        gybe_score,
        tack_score,
        lost_on_maneuvers,
        gybe_errors,
        tack_errors) = summary;

    let mut html = String::new();

    html.push_str(r#"<!DOCTYPE html>
<html lang="ru">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<style>
:root {
  --primary: #2563eb;
  --primary-light: #dbeafe;
  --bg: #f1f5f9;
  --surface: #ffffff;
  --text: #0f172a;
  --text-muted: #475569;
  --border: #e2e8f0;
  --shadow: 0 4px 12px rgba(0, 0, 0, 0.08);
  --radius: 14px;
  --success: #10b981;
  --warning: #f59e0b;
  --danger: #ef4444;
}
* { box-sizing: border-box; margin: 0; padding: 0; }
body {
  font-family: system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif;
  background: var(--bg);
  color: var(--text);
  line-height: 1.6;
  padding: 20px;
}
.container { max-width: 900px; margin: 0 auto; }
.page {
  background: var(--surface);
  border-radius: var(--radius);
  box-shadow: var(--shadow);
  padding: 24px;
  margin-bottom: 24px;
  page-break-after: always;
}
.cover { text-align: center; padding: 40px 24px; }
.cover h1 { font-size: 2.2rem; font-weight: 700; margin-bottom: 8px; letter-spacing: -0.5px; }
.cover p { color: var(--text-muted); font-size: 1.1rem; margin-bottom: 24px; }
.cover img {
  max-width: 100%; height: auto; border-radius: 10px;
  margin: 16px auto; border: 1px solid var(--border);
}
.maneuver-header {
  display: flex; justify-content: space-between; align-items: center;
  margin-bottom: 14px; flex-wrap: wrap; gap: 12px;
}
.score-badge {
  display: inline-flex; align-items: center; padding: 6px 14px;
  border-radius: 20px; font-weight: 700; font-size: 0.95rem;
}
.score-high { background: #dcfce7; color: #166534; }
.score-mid { background: #fef3c7; color: #92400e; }
.score-low { background: #fee2e2; color: #991b1b; }
.section { margin-bottom: 16px; }
.section-title {
  font-size: 1rem; font-weight: 600; margin-bottom: 8px;
  color: var(--text); border-bottom: 2px solid var(--border);
  padding-bottom: 6px;
}
ul { padding-left: 24px; margin: 8px 0; }
li { margin-bottom: 6px; }
ul.errors li { color: #b91c1c; }
ul.recs li { color: #1d4ed8; }
img.maneuver-img {
  width: 100%; max-width: 480px; height: auto; border-radius: 10px;
  margin: 12px auto; display: block; border: 1px solid var(--border);
}
.stat-grid {
  display: grid; grid-template-columns: repeat(auto-fit, minmax(130px, 1fr));
  gap: 14px; margin: 20px 0;
}
.stat-card {
  background: var(--primary-light); padding: 14px;
  border-radius: 10px; text-align: center;
}
.stat-card .value { font-size: 1.5rem; font-weight: 700; color: var(--primary); }
.stat-card .label { font-size: 0.75rem; color: var(--text-muted); margin-top: 4px; text-transform: uppercase; letter-spacing: 0.5px; }
.lost-time-box {
  background: #fff1f2; border: 1px solid #fecdd3; color: #9f1239;
  padding: 14px; border-radius: 10px; margin-top: 16px; font-weight: 500;
}
h2 { font-size: 1.5rem; margin-bottom: 12px; color: var(--text); }
p { margin-bottom: 10px; }
@media print {
  body { background: white; padding: 0; }
  .page { box-shadow: none; border: 1px solid #ccc; margin-bottom: 20px; break-inside: avoid; }
  .stat-card { background: #f8fafc; border: 1px solid #e2e8f0; }
  .cover { break-after: page; }
}
</style>
</head>
<body>
<div class="container">
"#);
    html.push_str("<div class='page cover'>");
    html.push_str("<h1>Отчёт по дистанции</h1>");
    html.push_str("<p>Анализ выполнения маневров и рекомендации</p>");
    html.push_str(&format!("<img src='{}' alt='Карта дистанции'>", track_img));
    html.push_str("</div>");

    for m in maneuvers {
        html.push_str("<div class='page'>");
        html.push_str(&format!("<h2>Манёвр #{} — {}</h2>", m.id, maneuver_type_ru(&m.maneuver_type)));

        let score_class = if m.score >= 8.0 { "score-high" } else if m.score >= 6.0 { "score-mid" } else { "score-low" };
        html.push_str(&format!("<div class='maneuver-header'><span></span><span class='score-badge {}'>Оценка: {:.1}</span></div>", score_class, m.score));

        html.push_str(&format!("<img src='{}' class='maneuver-img' alt='Манёвр #{}'>", m.image_path, m.id));

        html.push_str("<div class='section'>");
        html.push_str("<div class='section-title'>Анализ выполнения</div>");
        html.push_str(&format!("<p>{}</p>", m.analysis));
        html.push_str("</div>");

        if !m.errors.is_empty() {
            html.push_str("<div class='section'>");
            html.push_str("<div class='section-title'>Выявленные ошибки</div>");
            html.push_str("<ul class='errors'>");
            for e in &m.errors {
                html.push_str(&format!("<li>{}</li>", capitalize_first(translate_for_error(e))));
            }
            html.push_str("</ul></div>");

            html.push_str("<div class='section'>");
            html.push_str("<div class='section-title'>Рекомендации</div>");
            html.push_str("<ul class='recs'>");
            for r in build_recommendations(&m.errors) {
                html.push_str(&format!("<li>{}</li>", r));
            }
            html.push_str("</ul></div>");
        } else {
            html.push_str("<div class='section'>");
            html.push_str("<div class='section-title'>Результат</div>");
            html.push_str("<p style='color: var(--success); font-weight: 500;'>Ошибок не выявлено. Отличное выполнение!</p>");
            html.push_str("</div>");
        }

        html.push_str("</div>");
    }

    html.push_str("<div class='page'>");
    html.push_str("<h1>Итоговый анализ</h1>");

    html.push_str("<div class='stat-grid'>");
    html.push_str(&format!("<div class='stat-card'><div class='value'>{}</div><div class='label'>Всего маневров</div></div>", total_maneuvers));
    html.push_str(&format!("<div class='stat-card'><div class='value'>{}</div><div class='label'>Оверштагов</div></div>", tacks));
    html.push_str(&format!("<div class='stat-card'><div class='value'>{}</div><div class='label'>Фордевиндов</div></div>", gybes));
    html.push_str(&format!("<div class='stat-card'><div class='value'>{:.1}</div><div class='label'>Ср. оценка маневров</div></div>", maneuvers_score));
    html.push_str(&format!("<div class='stat-card'><div class='value'>{:.1}</div><div class='label'>Ср. оценка оверштагов</div></div>", tack_score));
    html.push_str(&format!("<div class='stat-card'><div class='value'>{:.1}</div><div class='label'>Ср. оценка фордевиндов</div></div>", gybe_score));
    html.push_str("</div>");

    if !gybe_errors.is_empty() {
        html.push_str("<div class='section'>");
        html.push_str("<div class='section-title'>Основные ошибки оверштагов</div>");
        html.push_str("<ul class='errors'>");
        for e in gybe_errors {
            html.push_str(&format!("<li>{}</li>", capitalize_first(translate_for_error(e))));
        }
        html.push_str("</ul></div>");
    }

    if !tack_errors.is_empty() {
        html.push_str("<div class='section'>");
        html.push_str("<div class='section-title'>Основные ошибки фордевиндов</div>");
        html.push_str("<ul class='errors'>");
        for e in tack_errors {
            html.push_str(&format!("<li>{}</li>", capitalize_first(translate_for_error(e))));
        }
        html.push_str("</ul></div>");
    }

    html.push_str(&format!("<div class='lost-time-box'>Потерянное время на маневрах: {:.1}</div>", lost_on_maneuvers));

    html.push_str("</div>");
    html.push_str("</div></body></html>");

    html
}

fn unique_maneuver_ids(df: &DataFrame) -> PolarsResult<Vec<u32>> {
    Ok(df
        .column("maneuver_id")?
        .u32()?
        .into_no_null_iter()
        .collect())
}
