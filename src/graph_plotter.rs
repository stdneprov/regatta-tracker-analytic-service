// src/graph_plotter.rs
use plotters::prelude::*;
use polars::prelude::*;
use std::path::Path;
use anyhow::Result;

fn extract_f64(df: &DataFrame, col: &str) -> Result<Vec<f64>> {
    Ok(df.column(col)?.f64()?.into_no_null_iter().collect())
}

fn extract_f32(df: &DataFrame, col: &str) -> Result<Vec<f32>> {
    Ok(df.column(col)?.f32()?.into_no_null_iter().collect())
}

fn extract_str(df: &DataFrame, col: &str) -> Result<Vec<String>> {
    Ok(df.column(col)?.str()?.into_iter().map(|s| s.unwrap_or("").to_string()).collect())
}

pub fn plot_race_track(
    track_df: &DataFrame,
    maneuvers_df: &DataFrame,
    output_path: &Path,
) -> Result<()> {
    let lats = extract_f64(track_df, "latitude")?;
    let lons = extract_f64(track_df, "longitude")?;
    let azimuths = extract_f32(track_df, "azimuth")?;
    let wind_azimuths = extract_f32(track_df, "wind_azimuth")?;
    let wind_speeds = extract_f32(track_df, "wind_speed")?;
    let maneuver_ids: Vec<Option<i32>> = track_df.column("maneuver_id")?.i32()?.into_iter().collect();
    let maneuver_centers = extract_str(track_df, "maneuver_center")?;

    if lats.is_empty() { return Err(anyhow::anyhow!("Empty track")); }

    let x_range = (lons.iter().cloned().fold(f64::INFINITY, f64::min) - 0.0001)
        ..(lons.iter().cloned().fold(f64::NEG_INFINITY, f64::max) + 0.0001);
    let y_range = (lats.iter().cloned().fold(f64::INFINITY, f64::min) - 0.0001)
        ..(lats.iter().cloned().fold(f64::NEG_INFINITY, f64::max) + 0.0001);

    let root = BitMapBackend::new(output_path, (1800, 1000)).into_drawing_area();
    root.fill(&WHITE)?;

    let mut chart = ChartBuilder::on(&root)
        .caption("Трасса гонки", ("sans-serif", 26).into_font())
        .margin(30)
        .x_label_area_size(50)
        .y_label_area_size(70)
        .build_cartesian_2d(x_range, y_range)?;

    chart.configure_mesh().draw()?;

    // Основная линия
    let pts: Vec<(f64, f64)> = lons.iter().zip(lats.iter()).map(|(x, y)| (*x, *y)).collect();
    chart.draw_series(LineSeries::new(pts, &BLUE))?;

    // Сегменты маневров
    if let Ok(mid_series) = maneuvers_df.column("maneuver_id")?.i32() {
        for mid in mid_series.into_no_null_iter() {
            if let Some(start) = maneuver_ids.iter().position(|&x| x == Some(mid)) {
                if let Some(end) = maneuver_ids.iter().rposition(|&x| x == Some(mid)) {
                    let seg: Vec<(f64, f64)> = (start..=end).map(|i| (lons[i], lats[i])).collect();
                    chart.draw_series(LineSeries::new(seg, &RED))?;
                }
            }
        }
    }

    // Центры + векторы
    // === В plot_race_track: рисуем круг через chart ===
    for i in 0..lons.len() {
        if !maneuver_centers[i].is_empty() {
            let (x, y) = (lons[i], lats[i]);
            
            // ✅ Круг через chart (координаты в данных, не в пикселях)
            chart.draw_series(
                std::iter::once((x, y))
                    .map(|(x, y)| Circle::new((x, y), 7.0, RED.filled()))
            )?;

            // Векторы — оставляем как было (они уже через chart)
            let rad = (azimuths[i] as f64).to_radians();
            let scale = 0.0006_f64;
            let dx = rad.sin() * scale;
            let dy = rad.cos() * scale;
            chart.draw_series(LineSeries::new(vec![(x, y), (x + dx, y + dy)], &GREEN))?;

            let w_rad = ((wind_azimuths[i] as f64 + 180.0) % 360.0).to_radians();
            let w_scale = (wind_speeds[i] as f64) * 0.00008;
            let w_dx = w_rad.sin() * w_scale;
            let w_dy = w_rad.cos() * w_scale;
            let gray = RGBColor(128, 128, 128);
            chart.draw_series(LineSeries::new(vec![(x, y), (x + w_dx, y + w_dy)], &gray))?;
        }
    }

    root.present()?;
    Ok(())
}

pub fn plot_maneuver(
    track_df: &DataFrame,
    maneuver_id: i32,
    maneuvers_df: &DataFrame,
    output_path: &Path,
) -> Result<()> {
    let m_row = maneuvers_df.clone().lazy()
        .filter(col("maneuver_id").eq(lit(maneuver_id)))
        .collect()?;

    let start_idx = m_row.column("maneuver_start")?.i64()?.get(0).unwrap_or(0) as usize;
    let end_idx = m_row.column("maneuver_end")?.i64()?.get(0).unwrap_or(0) as usize;
    let m_type = m_row.column("maneuver_type")?.str()?.get(0).unwrap_or("unknown");
    let score = m_row.column("score")?.f32()?.get(0).unwrap_or(0.0);
    let time_loss = m_row.column("time_loss")?.f32()?.get(0).unwrap_or(0.0);
    let errors = m_row.column("error_codes")?.str()?.get(0).unwrap_or("").to_string();

    let segment = track_df.slice(start_idx as i64, (end_idx - start_idx + 1) as usize);
    let velocities = extract_f32(&segment, "velocity")?;
    let azimuths = extract_f32(&segment, "azimuth")?;
    let wind_azimuths = extract_f32(&segment, "wind_azimuth")?;

    let x_range = 0f64..(velocities.len() as f64);
    
    // ✅ ИСПРАВЛЕНО: y_range должен быть f64, не f32
    let y_max = velocities.iter().cloned().fold(0f32, f32::max) as f64 * 1.2;
    let y_range = 0f64..y_max;

    let root = BitMapBackend::new(output_path, (1200, 600)).into_drawing_area();
    root.fill(&WHITE)?;

    let title = format!("Маневр #{} ({})", maneuver_id, if m_type == "tack" { "оверштаг" } else { "фордевинд" });
    let mut chart = ChartBuilder::on(&root)
        .caption(&title, ("sans-serif", 20).into_font())
        .margin(30)
        .x_label_area_size(40)
        .y_label_area_size(50)
        .build_cartesian_2d(x_range, y_range)?;

    chart.configure_mesh().x_desc("Точка").y_desc("Скорость").draw()?;

    // Скорость: ВСЕ координаты — (f64, f64)
    let speed_data: Vec<(f64, f64)> = velocities.iter()
        .enumerate()
        .map(|(i, &v)| (i as f64, v as f64))
        .collect();
    chart.draw_series(LineSeries::new(speed_data.clone(), &BLUE))?;
    chart.draw_series(AreaSeries::new(speed_data, 0.0, &BLUE.mix(0.2)))?;

    // Мин. скорость
    if let Some((idx, min_v)) = velocities.iter().enumerate().min_by(|a, b| a.1.partial_cmp(b.1).unwrap()) {
        // ✅ ИСПРАВЛЕНО: размер круга — 6.0 (f64), не 6i32
        chart.draw_series(vec![Circle::new((idx as f64, *min_v as f64), 6.0, RED.filled())])?;
    }

    // Векторы: все координаты — (f64, f64)
    for i in (0..velocities.len()).step_by(4) {
        let bx = i as f64;
        let by = velocities[i] as f64;
        let rad = (azimuths[i] as f64).to_radians();
        chart.draw_series(LineSeries::new(vec![(bx, by), (bx + rad.sin()*0.25, by + rad.cos()*0.25)], &GREEN)).ok();
        let w_rad = ((wind_azimuths[i] as f64 + 180.0) % 360.0).to_radians();
        let gray = RGBColor(128, 128, 128);
        chart.draw_series(LineSeries::new(vec![(bx, by), (bx + w_rad.sin()*0.15, by + w_rad.cos()*0.15)], &gray)).ok();
    }

    // Текст
    let font = ("sans-serif", 12).into_font();
    root.draw(&Text::new(format!("Score: {:.1} | Потеря: {:.2}с", score, time_loss), (20, 20), font))?;
    if !errors.is_empty() {
        let red_font = ("sans-serif", 12).into_font().color(&RED);
        root.draw(&Text::new(format!("⚠ {}", errors), (20, 40), red_font))?;
    }

    root.present()?;
    Ok(())
}
