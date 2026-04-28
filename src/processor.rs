use anyhow::Result;
use tracing::{info};
use polars::prelude::*;
use std::io::{BufReader, Cursor};
use chrono::{DateTime, Utc};
use gpx::{read, Gpx, TrackSegment, Time};
use std::f64::consts::PI;

use crate::wind_api::{WindData, WindService};
use crate::reporter;

#[derive(Clone, Copy, Debug)]
pub struct SimpleKalman {
    x: f64,
    p: f64,
    q: f64,
    r: f64,
}

impl SimpleKalman {
    pub fn new(initial: f64, q: f64, r: f64) -> Self {
        Self { x: initial, p: 1.0, q, r }
    }
    
    #[inline]
    pub fn step(&mut self, measurement: f64) -> f64 {
        self.p += self.q;
        let k = self.p / (self.p + self.r);
        self.x += k * (measurement - self.x);
        self.p = (1.0 - k) * self.p;
        self.x
    }
}

pub fn smooth_column_kalman(column: &Series, q: f64, r: f64) -> PolarsResult<Series> {
    let ca = column.f64()?;
    let initial = ca.into_iter().flatten().next().unwrap_or(0.0);
    let mut kf = SimpleKalman::new(initial, q, r);
    
    let result: Float64Chunked = ca
        .into_iter()
        .map(|opt| opt.map(|v| kf.step(v)))
        .collect();
    
    Ok(result.into_series())
}

pub fn smooth_with_kalman_eager(df: &DataFrame, q: f64, r: f64) -> PolarsResult<DataFrame> {
    let smooth_lat = smooth_column_kalman(df.column("latitude")?.as_series().unwrap(), q, r)?;
    let smooth_lon = smooth_column_kalman(df.column("longitude")?.as_series().unwrap(), q, r)?;
    
    let mut result = df.clone();
    result.with_column(smooth_lat.with_name("latitude".into()))?;
    result.with_column(smooth_lon.with_name("longitude".into()))?;
    
    Ok(result)
}

#[inline]
fn wrap_360(angle: f64) -> f64 {
    let mut a = angle % 360.0;
    if a < 0.0 { a += 360.0; }
    a
}

#[inline]
fn diff_180(measurement: f64, estimate: f64) -> f64 {
    let d = (measurement - estimate) % 360.0;
    if d > 180.0 { d - 360.0 } 
    else if d < -180.0 { d + 360.0 } 
    else { d }
}

#[derive(Clone, Copy, Debug)]
pub struct AzimuthKalman {
    x: f64,
    p: f64,
    q: f64,
    r: f64,          // Шум измерения (точность GPS/датчика)
    initialized: bool,
}

impl AzimuthKalman {
    pub fn new(q: f64, r: f64) -> Self {
        Self { x: 0.0, p: 1.0, q, r, initialized: false }
    }

    #[inline]
    pub fn step(&mut self, measurement: Option<f64>) -> Option<f64> {
        match measurement {
            None => self.initialized.then_some(self.x), // Храним последнюю валидную оценку
            Some(m) => {
                let m_wrapped = wrap_360(m);
                if !self.initialized {
                    self.x = m_wrapped;
                    self.p = 1.0;
                    self.initialized = true;
                    return Some(self.x);
                }

                self.p += self.q;
                
                let k = self.p / (self.p + self.r);
                
                let diff = diff_180(m_wrapped, self.x);
                
                self.x = wrap_360(self.x + k * diff);
                self.p = ((1.0 - k) * self.p).max(0.0);

                Some(self.x)
            }
        }
    }
}

pub fn smooth_azimuth_kalman(column: &Series, q: f64, r: f64) -> PolarsResult<Series> {
    let ca = column.f64()?;
    let mut kf = AzimuthKalman::new(q, r);
    
    let result: Float64Chunked = ca
        .into_iter()
        .map(|opt| kf.step(opt))
        .collect();
    
    Ok(result.into_series())
}

pub fn smooth_azimuth_with_kalman_eager(df: &DataFrame, q: f64, r: f64) -> PolarsResult<DataFrame> {
    let smooth_lon = smooth_azimuth_kalman(df.column("azimuth")?.as_series().unwrap(), q, r)?;
    
    let mut result = df.clone();
    result.with_column(smooth_lon.with_name("azimuth".into()))?;
    
    Ok(result)
}

fn datetime_to_millis(datetime_str: &str) -> Result<i64, chrono::ParseError> {
    let dt: DateTime<Utc> = datetime_str.parse()?;
    Ok(dt.timestamp_millis())
}

fn get_time_millis(time: Option<Time>) -> Option<i64> {
    time.and_then(|t| t.format().ok())
        .and_then(|s| datetime_to_millis(&s).ok())
}

#[derive(Debug, Clone)]
pub struct ManeuverSegmentParams {
    pub yaw_rate_threshold: f64,
    pub vmg_drop_threshold: f64,
    pub vmg_base_lookback: usize,
    pub max_consecutive_gaps: usize,
    pub max_expansion: usize,
    pub min_segment_length: usize,
    pub min_center_gap: usize,
}

impl Default for ManeuverSegmentParams {
    fn default() -> Self {
        Self {
            yaw_rate_threshold: 0.2,
            vmg_drop_threshold: 0.6,
            vmg_base_lookback: 25,
            max_consecutive_gaps: 2,
            max_expansion: 80,
            min_segment_length: 4,
            min_center_gap: 3,
        }
    }
}

#[derive(Debug)]
struct Segment {
    start: usize,
    end: usize,
    center: usize,
    m_type: String,
}

pub fn segment_maneuvers_adaptive(
    df: &DataFrame,
    params: ManeuverSegmentParams,
) -> PolarsResult<DataFrame> {
    let n = df.height();
    if n == 0 {
        return add_null_columns(df, n);
    }

    let mc_col = df.column("maneuver_center")?.str()?;
    let yaw_rate_col = df.column("yaw_rate")?.f64()?;
    let vmg_col = df.column("vmg")?.f64()?;

    let mut centers: Vec<(usize, String)> = Vec::new();
    let mut last_idx: Option<usize> = None;
    for (i, val) in mc_col.into_iter().enumerate() {
        if let Some(t) = val {
            if last_idx.map_or(true, |prev| i - prev >= params.min_center_gap) {
                centers.push((i, t.to_string()));
                last_idx = Some(i);
            }
        }
    }
    if centers.is_empty() {
        return add_null_columns(df, n);
    }

    let mut segments: Vec<Segment> = Vec::with_capacity(centers.len());
    for (idx, m_type) in &centers {
        let base_vmg = compute_base_vmg(*idx, vmg_col, params.vmg_base_lookback);
        let (raw_start, raw_end) = expand_boundaries(
            *idx, yaw_rate_col, vmg_col, base_vmg, n, &params,
        );
        segments.push(Segment {
            start: raw_start.min(*idx),
            end: raw_end.max(*idx),
            center: *idx,
            m_type: m_type.clone(),
        });
    }

    for i in 0..segments.len().saturating_sub(1) {
        let mid = (segments[i].center + segments[i + 1].center) / 2;
        if segments[i].end > mid {
            segments[i].end = mid;
        }
        if segments[i + 1].start <= mid {
            segments[i + 1].start = mid + 1;
        }
    }

    let mut maneuver_ids: Vec<Option<u32>> = vec![None; n];
    let mut maneuver_types: Vec<Option<String>> = vec![None; n];

    for (seg_idx, seg) in segments.iter().enumerate() {
        if seg.start > seg.end { continue; } // сегмент схлопнулся (обработан фильтром ниже)
        let uid = (seg_idx + 1) as u32;
        for i in seg.start..=seg.end {
            maneuver_ids[i] = Some(uid);
            maneuver_types[i] = Some(seg.m_type.clone());
        }
    }

    let mut counts = vec![0usize; segments.len()];
    for &id_opt in &maneuver_ids {
        if let Some(id) = id_opt {
            counts[(id - 1) as usize] += 1;
        }
    }
    for (i, &count) in counts.iter().enumerate() {
        if count < params.min_segment_length {
            let uid = (i + 1) as u32;
            for j in 0..n {
                if maneuver_ids[j] == Some(uid) {
                    maneuver_ids[j] = None;
                    maneuver_types[j] = None;
                }
            }
        }
    }

    let mut df_out = df.clone();
    df_out.with_column(Series::new(
        PlSmallStr::from_static("maneuver_id"),
        maneuver_ids,
    ))?;
    df_out.with_column(Series::new(
        PlSmallStr::from_static("maneuver_segment_type"),
        maneuver_types,
    ))?;

    Ok(df_out)
}

fn compute_base_vmg(center: usize, vmg: &Float64Chunked, lookback: usize) -> f64 {
    let start = center.saturating_sub(lookback);
    let mut vals: Vec<f64> = (start..center)
        .filter_map(|i| vmg.get(i).map(|v| v.abs()))
        .collect();
    if vals.len() < 3 {
        return 1.0; // fallback
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
    vals[vals.len() / 2]
}

fn expand_boundaries(
    center: usize,
    yaw_rate: &Float64Chunked,
    vmg: &Float64Chunked,
    base_vmg: f64,
    n: usize,
    params: &ManeuverSegmentParams,
) -> (usize, usize) {
    let is_active = |idx: usize| -> bool {
        let yaw = yaw_rate.get(idx).unwrap_or(0.0).abs();
        if yaw >= params.yaw_rate_threshold {
            return true;
        }
        if let Some(v) = vmg.get(idx) {
            if v.abs() / base_vmg.max(0.01) < params.vmg_drop_threshold {
                return true;
            }
        }
        false
    };

    let mut start = center;
    let mut gaps = 0;
    for i in (0..center).rev() {
        if center - i > params.max_expansion { break; }
        if is_active(i) { start = i; gaps = 0; }
        else { gaps += 1; if gaps > params.max_consecutive_gaps { break; } }
    }

    let mut end = center;
    gaps = 0;
    for i in (center + 1)..n {
        if i - center > params.max_expansion { break; }
        if is_active(i) { end = i; gaps = 0; }
        else { gaps += 1; if gaps > params.max_consecutive_gaps { break; } }
    }

    (start, end)
}

fn add_null_columns(df: &DataFrame, n: usize) -> PolarsResult<DataFrame> {
    let mut df_out = df.clone();
    df_out.with_column(Series::new(
        PlSmallStr::from_static("maneuver_id"),
        vec![None::<u32>; n],
    ))?;
    df_out.with_column(Series::new(
        PlSmallStr::from_static("maneuver_segment_type"),
        vec![None::<String>; n],
    ))?;
    Ok(df_out)
}

pub fn analyze_maneuvers(result_df: &DataFrame) -> PolarsResult<DataFrame> {
    let n_total = result_df.height();
    if n_total == 0 {
        return Ok(DataFrame::empty());
    }

    let df_idx = result_df.clone().lazy().with_row_index("row_idx", None).collect()?;

    let mut summary = df_idx
        .lazy()
        .filter(col("maneuver_id").is_not_null())
        .group_by([col("maneuver_id")])
        .agg([
            col("maneuver_segment_type").first().alias("maneuver_type"),
            col("row_idx").first().alias("maneuver_start"),
            col("row_idx").last().alias("maneuver_end"),
            ((col("timestamps_millis").last() - col("timestamps_millis").first()) / lit(1000.0))
                .alias("maneuver_duration"),
            col("velocity").first().alias("entry_speed"),
            col("velocity").last().alias("exit_speed"),
            col("velocity").min().alias("min_speed"),
            col("twa").first().alias("entry_twa"),
            col("twa").last().alias("exit_twa"),
            col("twa").first().alias("twa_at_start"),
            col("wind_speed").first().alias("wind_speed_at_start"),
            col("vmg").first().alias("vmg_start"),
            col("vmg").min().alias("vmg_min"),
            col("azimuth").first().alias("azimuth_start"),
            col("azimuth").last().alias("azimuth_end"),
            col("yaw_rate").mean().alias("yaw_rate_avg"),
        ])
        .sort_by_exprs(
            [col("maneuver_id")],
            SortMultipleOptions::default().with_order_descending(false),
        )
        .collect()?;

    let n_maneuvers = summary.height();
    // if n_maneuvers == 0 {
    //     add_empty_maneuver_columns(&mut summary)?;
    //     return Ok(summary);
    // }

    let ts_orig = result_df.column("timestamps_millis")?.i64()?;
    let vel_orig = result_df.column("velocity")?.f64()?;
    let _yaw_orig = result_df.column("yaw_rate")?.f64()?; // пока не используется, но оставляем
    let has_heel = result_df.get_column_index("heel").is_some();
    let heel_orig = if has_heel { 
        Some(result_df.column("heel")?.f64()?) 
    } else { None };

    // Массивы для сложных метрик
    let mut recovery_times = Vec::with_capacity(n_maneuvers);
    let mut azimuth_deltas = Vec::with_capacity(n_maneuvers);
    let mut vmg_losses = Vec::with_capacity(n_maneuvers);
    let mut speed_losses = Vec::with_capacity(n_maneuvers);
    let mut time_losses = Vec::with_capacity(n_maneuvers);
    let mut error_codes_list = Vec::with_capacity(n_maneuvers);
    let mut success_flags = Vec::with_capacity(n_maneuvers);
    let mut scores = Vec::with_capacity(n_maneuvers);
    let mut max_heels = Vec::with_capacity(n_maneuvers);

    // Ссылки на агрегированные колонки
    let starts = summary.column("maneuver_start")?.u32()?;
    let ends = summary.column("maneuver_end")?.u32()?;
    let durations = summary.column("maneuver_duration")?.f64()?;
    let entry_spd = summary.column("entry_speed")?.f64()?;
    let min_spd = summary.column("min_speed")?.f64()?;
    let entry_twa = summary.column("entry_twa")?.f64()?;
    let exit_twa = summary.column("exit_twa")?.f64()?;
    let vmg_start = summary.column("vmg_start")?.f64()?;
    let vmg_min = summary.column("vmg_min")?.f64()?;
    let az_start = summary.column("azimuth_start")?.f64()?;
    let az_end = summary.column("azimuth_end")?.f64()?;
    let yaw_avg = summary.column("yaw_rate_avg")?.f64()?;

    for i in 0..n_maneuvers {
        let s_idx = starts.get(i).unwrap_or(0) as usize;
        let e_idx = ends.get(i).unwrap_or(0) as usize;
        let dur = durations.get(i).unwrap_or(0.0);
        let e_spd = entry_spd.get(i).unwrap_or(0.0);
        let m_spd = min_spd.get(i).unwrap_or(0.0);
        let e_twa = entry_twa.get(i).unwrap_or(0.0);
        let x_twa = exit_twa.get(i).unwrap_or(0.0);
        let v_start = vmg_start.get(i).unwrap_or(0.0);
        let v_min = vmg_min.get(i).unwrap_or(0.0);
        let a_start = az_start.get(i).unwrap_or(0.0);
        let a_end = az_end.get(i).unwrap_or(0.0);
        let y_avg = yaw_avg.get(i).unwrap_or(0.0);

        let target_vel = e_spd * 0.95;
        let mut rec_time = 0.0;
        let end_ts = ts_orig.get(e_idx).unwrap_or(0);
        let lookahead_limit = (e_idx + 300).min(n_total);
        for j in (e_idx + 1)..lookahead_limit {
            if vel_orig.get(j).unwrap_or(0.0) >= target_vel {
                let ts_j = ts_orig.get(j).unwrap_or(0);
                rec_time = (ts_j - end_ts) as f64 / 1000.0;
                break;
            }
        }
        recovery_times.push(rec_time);

        let mut delta = a_end - a_start;
        while delta > 180.0 { delta -= 360.0; }
        while delta < -180.0 { delta += 360.0; }
        azimuth_deltas.push(delta);

        vmg_losses.push((v_start - v_min).max(0.0));
        speed_losses.push((e_spd - m_spd).max(0.0));

        let avg_spd_slice = vel_orig.slice(s_idx as i64, e_idx - s_idx + 1).mean().unwrap_or(0.0);
        let t_loss = if e_spd > 0.1 { dur * (1.0 - avg_spd_slice / e_spd) } else { 0.0 };
        time_losses.push(t_loss.max(0.0));

        let mut errors = Vec::new();
        if m_spd < 1.5 { errors.push("stalled_tack"); }
        if delta.abs() > (e_twa.abs() * 1.5 + 15.0) { errors.push("overshoot"); }
        if rec_time > dur * 1.5 { errors.push("late_trim"); }
        if y_avg.abs() > 2.0 { errors.push("sail_tangle"); }
        error_codes_list.push(errors.join(";"));
        success_flags.push(errors.is_empty());

        let mut score = 100.0;
        score -= speed_losses[i].min(8.0) * 2.5;
        score -= recovery_times[i].min(25.0) * 1.2;
        score -= vmg_losses[i].min(6.0) * 3.0;
        score -= errors.len() as f64 * 10.0;
        score = score.max(0.0).min(100.0);
        scores.push(score);

        let mx_heel = if let Some(heel) = heel_orig {
            heel.slice(s_idx as i64, e_idx - s_idx + 1).max().unwrap_or(0.0)
        } else { 0.0 };
        max_heels.push(mx_heel);
    }

    summary.with_column(Series::new(PlSmallStr::from_static("recovery_time_sec"), recovery_times))?;
    summary.with_column(Series::new(PlSmallStr::from_static("vmg_loss"), vmg_losses))?;
    summary.with_column(Series::new(PlSmallStr::from_static("speed_loss"), speed_losses))?;
    summary.with_column(Series::new(PlSmallStr::from_static("azimuth_delta"), azimuth_deltas))?;
    summary.with_column(Series::new(PlSmallStr::from_static("error_codes"), error_codes_list))?;
    summary.with_column(Series::new(PlSmallStr::from_static("success_flag"), success_flags))?;
    summary.with_column(Series::new(PlSmallStr::from_static("score"), scores))?;
    summary.with_column(Series::new(PlSmallStr::from_static("time_loss"), time_losses))?;

    
    summary.lazy()
    .select([
        col("maneuver_id"),
        col("maneuver_duration"),
        col("maneuver_type"),
        col("maneuver_start"),
        col("maneuver_end"),
        col("entry_speed"),
        col("exit_speed"),
        col("min_speed"),
        col("entry_twa"),
        col("exit_twa"),
        col("recovery_time_sec"),
        col("wind_speed_at_start"),
        col("twa_at_start"),
        col("success_flag"),
        col("error_codes"),
        col("vmg_loss"),
        col("speed_loss"),
        col("azimuth_delta"),
        col("yaw_rate_avg"),
        col("score"),
        col("time_loss"),
    ]).collect()
}

pub fn add_tacking_id_column(
    df: &DataFrame,
    max_gap_rows: usize,  // макс. количество строк разрыва между таками в одной лавировке
) -> PolarsResult<DataFrame> {
    let n = df.height();
    if n == 0 {
        return add_null_tacking_column(df);
    }

    let seg_types = df.column("maneuver_segment_type")?.str()?;
    
    // Собираем индексы всех строк, которые являются таками
    let tack_rows: Vec<usize> = seg_types
        .into_iter()
        .enumerate()
        .filter_map(|(i, val)| val.filter(|v| *v == "tack").map(|_| i))
        .collect();
    
    if tack_rows.is_empty() {
        return add_null_tacking_column(df);
    }

    // Группируем последовательные таки с учётом допустимого разрыва
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut current_group = vec![tack_rows[0]];
    
    for &idx in tack_rows.iter().skip(1) {
        let prev = *current_group.last().unwrap();
        // Если разрыв <= max_gap_rows — продолжаем текущую лавировку
        // +1 потому что индексы идут подряд: 10,11,12 → разрыв 1 между 10 и 11
        if idx - prev <= max_gap_rows + 1 {
            current_group.push(idx);
        } else {
            groups.push(std::mem::take(&mut current_group));
            current_group = vec![idx];
        }
    }
    if !current_group.is_empty() {
        groups.push(current_group);
    }

    // Создаём результат: для каждой строки — либо ID лавировки, либо None
    let mut tacking_ids: Vec<Option<u32>> = vec![None; n];
    
    for (leg_id, group) in groups.iter().enumerate() {
        if group.is_empty() { continue; }
        
        let leg_num = (leg_id + 1) as u32; // нумерация с 1
        let start = *group.first().unwrap();
        let end = *group.last().unwrap();
        
        // Заполняем ВСЕ строки в диапазоне [start, end], а не только сами таки
        // Это захватывает промежуточные данные между оверштагами внутри лавировки
        for i in start..=end {
            tacking_ids[i] = Some(leg_num);
        }
    }

    let mut result = df.clone();
    result.with_column(Series::new(
        PlSmallStr::from_static("tacking_id"),
        tacking_ids,
    ))?;
    
    Ok(result)
}

fn add_null_tacking_column(df: &DataFrame) -> PolarsResult<DataFrame> {
    let n = df.height();
    let mut result = df.clone();
    result.with_column(Series::new(
        PlSmallStr::from_static("tacking_id"),
        vec![None::<u32>; n],
    ))?;
    Ok(result)
}


pub fn analyze_tacking_periods(
    df: &DataFrame,
) -> PolarsResult<DataFrame> {
    let df_tacking = df
        .clone()
        .lazy()
        .filter(col("tacking_id").is_not_null())
        .with_row_index("row_idx", None)
        .collect()?;
    
    if df_tacking.height() == 0 {
        return Ok(empty_tacking_summary());
    }

    // Группируем по tacking_id и считаем агрегаты
    let summary = df_tacking
        .lazy()
        .group_by([col("tacking_id")])
        .agg([
            // Временные метки и индексы
            col("row_idx").first().alias("tacking_start"),
            col("row_idx").last().alias("tacking_end"),
            ((col("timestamps_millis").last() - col("timestamps_millis").first()).cast(DataType::Float64) / lit(1000.0))
                .alias("tacking_duration"),
            
            // Скоростные метрики
            col("vmg").mean().alias("vmg_avg"),
            col("velocity").mean().alias("speed_avg"),
            
            // Количество таков в периоде
            col("maneuver_segment_type")
                .filter(col("maneuver_segment_type").eq(lit("tack")))
                .count()
                .cast(DataType::UInt32)
                .alias("tack_count"),
            
            // Угол атаки: средний |TWA| в периоде
            col("twa").abs().mean().alias("attack_angle"),
            
            // Для расчёта потери расстояния
            col("velocity").sum().alias("total_speed_sum"),
            col("vmg").sum().alias("total_vmg_sum"),
            col("timestamps_millis").count().alias("point_count"),
        ])
        .collect()?;

    // Пост-обработка: расчёт distance_loss_per_tack
    let mut result = summary;
    
    let total_speed = result.column("total_speed_sum")?.f64()?;
    let total_vmg = result.column("total_vmg_sum")?.f64()?;
    let point_count = result.column("point_count")?.u32()?;
    let tack_count = result.column("tack_count")?.u32()?;
    
    let distance_loss: Vec<Option<f64>> = (0..result.height())
        .map(|i| {
            let spd = total_speed.get(i)?;
            let vmg = total_vmg.get(i)?;
            let cnt = point_count.get(i)? as f64;
            let tacks = tack_count.get(i)?.max(1) as f64;
            
            // Потеря = (speed_avg - vmg_avg) * dt / tacks
            let loss = ((spd - vmg) / cnt).max(0.0) / tacks;
            Some(loss)
        })
        .collect();
    
    // Удаляем временные колонки
    result.drop_in_place("total_speed_sum")?;
    result.drop_in_place("total_vmg_sum")?;
    result.drop_in_place("point_count")?;
    
    result.with_column(Series::new(
        PlSmallStr::from_static("distance_loss_per_tack"),
        distance_loss,
    ))?;

    // Финальный отбор колонок в нужном порядке (через lazy, т.к. select требует выражений)
    result
        .lazy()
        .sort(
            ["tacking_id"],
            SortMultipleOptions::default().with_order_descending(false)
        )
        .select([
            col("tacking_id"),
            col("tacking_duration"),
            col("tacking_start"),
            col("tacking_end"),
            col("distance_loss_per_tack"),
            col("vmg_avg"),
            col("speed_avg"),
            col("tack_count"),
            col("attack_angle"),
        ])
        .collect()
}

fn empty_tacking_summary() -> DataFrame {
    df![
        "tacking_id" => Vec::<u32>::new(),
        "tacking_duration" => Vec::<f64>::new(),
        "tacking_start" => Vec::<u32>::new(),
        "tacking_end" => Vec::<u32>::new(),
        "distance_loss_per_tack" => Vec::<f64>::new(),
        "vmg_avg" => Vec::<f64>::new(),
        "speed_avg" => Vec::<f64>::new(),
        "tack_count" => Vec::<u32>::new(),
        "attack_angle" => Vec::<f64>::new(),
    ].unwrap()
}

/// Анализирует весь трек и возвращает итоговую сводную строку
pub fn analyze_track_summary(
    track_df: &DataFrame,
    maneuvers_df: &DataFrame,
) -> PolarsResult<DataFrame> {
    if track_df.height() == 0 {
        return Ok(empty_track_summary());
    }

    // Базовые метрики из трека
    let timestamps = track_df.column("timestamps_millis")?.i64()?;
    let velocity = track_df.column("velocity")?.f64()?;
    let vmg = track_df.column("vmg")?.f64()?;
    let latitude = track_df.column("latitude")?.f64()?;
    let longitude = track_df.column("longitude")?.f64()?;
    
    // ⏱ Время от старта до финиша
    let start_ts = timestamps.iter().flatten().min().unwrap_or(0);
    let end_ts = timestamps.iter().flatten().max().unwrap_or(0);
    let elapsed_time = ((end_ts - start_ts) as f64 / 1000.0).max(0.0);
    
    // 📊 Средняя скорость и VMG
    let speed_avg = velocity.mean().unwrap_or(0.0);
    let vmg_avg = vmg.mean().unwrap_or(0.0);
    
    // 📈 Медиана скорости и VMG
    let mut speed_vals: Vec<f64> = velocity.into_iter().flatten().collect();
    let mut vmg_vals: Vec<f64> = vmg.into_iter().flatten().collect();
    speed_vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
    vmg_vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let speed_mean = if speed_vals.is_empty() { 0.0 } else { speed_vals[speed_vals.len() / 2] };
    let vmg_mean = if vmg_vals.is_empty() { 0.0 } else { vmg_vals[vmg_vals.len() / 2] };
    
    // 🗺 Пройденное расстояние (сумма всех сегментов по Haversine)
    let earth_radius = 6371000.0;
    let deg_to_rad = std::f64::consts::PI / 180.0;
    
    let mut total_distance = 0.0;
    let lats: Vec<Option<f64>> = latitude.into_iter().collect();
    let lons: Vec<Option<f64>> = longitude.into_iter().collect();
    
    for i in 1..lats.len() {
        if let (Some(lat1), Some(lon1), Some(lat2), Some(lon2)) = 
            (lats[i-1], lons[i-1], lats[i], lons[i]) 
        {
            let dlat = (lat2 - lat1) * deg_to_rad;
            let dlon = (lon2 - lon1) * deg_to_rad;
            let a = (dlat/2.0).sin().powi(2) + 
                    (lat1 * deg_to_rad).cos() * (lat2 * deg_to_rad).cos() * (dlon/2.0).sin().powi(2);
            total_distance += 2.0 * earth_radius * a.sqrt().asin();
        }
    }
    
    // 🎯 Прямое расстояние от старта до финиша (по хорде)
    let path = if let (Some(lat_start), Some(lon_start), Some(lat_end), Some(lon_end)) = 
        (latitude.first(), longitude.first(), latitude.last(), longitude.last()) 
    {
        let dlat = (lat_end - lat_start) * deg_to_rad;
        let dlon = (lon_end - lon_start) * deg_to_rad;
        let a = (dlat/2.0).sin().powi(2) + 
                (lat_start * deg_to_rad).cos() * (lat_end * deg_to_rad).cos() * (dlon/2.0).sin().powi(2);
        2.0 * earth_radius * a.sqrt().asin()
    } else {
        0.0
    };
    
    // 🔄 Метрики из таблицы маневров
    let mut tacks_count = 0u32;
    let mut gybes_count = 0u32;
    let mut tack_scores: Vec<f64> = Vec::new();
    let mut gybe_scores: Vec<f64> = Vec::new();
    let mut all_scores: Vec<f64> = Vec::new();
    let mut tack_errors: Vec<String> = Vec::new();
    let mut gybe_errors: Vec<String> = Vec::new();
    let mut lost_on_maneuvers = 0.0;
    
    if maneuvers_df.height() > 0 {
        let m_type = maneuvers_df.column("maneuver_type")?.str()?;
        let m_score = maneuvers_df.column("score")?.f64()?;
        let m_errors = maneuvers_df.column("error_codes")?.str()?;
        let m_time_loss = maneuvers_df.column("time_loss")?.f64()?;
        
        for i in 0..maneuvers_df.height() {
            let m_type_val = m_type.get(i);
            let score = m_score.get(i);
            let errors = m_errors.get(i);
            let time_loss = m_time_loss.get(i).unwrap_or(0.0);
            
            lost_on_maneuvers += time_loss;
            
            match m_type_val {
                Some("tack") => {
                    tacks_count += 1;
                    if let Some(s) = score { tack_scores.push(s); }
                    if let Some(e) = errors {
                        if !e.is_empty() { tack_errors.push(e.to_string()); }
                    }
                }
                Some("gybe") => {
                    gybes_count += 1;
                    if let Some(s) = score { gybe_scores.push(s); }
                    if let Some(e) = errors {
                        if !e.is_empty() { gybe_errors.push(e.to_string()); }
                    }
                }
                _ => {}
            }
            
            if let Some(s) = score {
                all_scores.push(s);
            }
        }
    }
    
    // 🧮 Медианные оценки
    let median_score = |mut scores: Vec<f64>| -> Option<f64> {
        if scores.is_empty() { return None; }
        scores.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mid = scores.len() / 2;
        if scores.len() % 2 == 0 {
            Some((scores[mid - 1] + scores[mid]) / 2.0)
        } else {
            Some(scores[mid])
        }
    };
    
    let tack_score = median_score(tack_scores);
    let gybe_score = median_score(gybe_scores);
    let maneuvers_score = median_score(all_scores);
    
    // 📋 Формируем итоговую строку
    let summary = df![
        "ellapsed_time" => vec![elapsed_time],
        "lost_on_maneuvers" => vec![lost_on_maneuvers],
        "speed_avg" => vec![speed_avg],
        "vmg_avg" => vec![vmg_avg],
        "speed_mean" => vec![speed_mean],
        "vmg_mean" => vec![vmg_mean],
        "path" => vec![path],              // прямое расстояние старт→финиш
        "distance" => vec![total_distance], // фактический пройденный путь
        "tacks" => vec![tacks_count],
        "gybes" => vec![gybes_count],
        "tack_score" => vec![tack_score],
        "gybe_score" => vec![gybe_score],
        "maneuvers_score" => vec![maneuvers_score],
        "tack_errors" => vec![if tack_errors.is_empty() { None } else { Some(tack_errors.join(";")) }],
        "gybe_errors" => vec![if gybe_errors.is_empty() { None } else { Some(gybe_errors.join(";")) }],
    ]?;
    
    Ok(summary)
}

fn empty_track_summary() -> DataFrame {
    df![
        "ellapsed_time" => Vec::<f64>::new(),
        "lost_on_maneuvers" => Vec::<f64>::new(),
        "speed_avg" => Vec::<f64>::new(),
        "vmg_avg" => Vec::<f64>::new(),
        "speed_mean" => Vec::<f64>::new(),
        "vmg_mean" => Vec::<f64>::new(),
        "path" => Vec::<f64>::new(),
        "distance" => Vec::<f64>::new(),
        "tacks" => Vec::<u32>::new(),
        "gybes" => Vec::<u32>::new(),
        "tack_score" => Vec::<Option<f64>>::new(),
        "gybe_score" => Vec::<Option<f64>>::new(),
        "maneuvers_score" => Vec::<Option<f64>>::new(),
        "tack_errors" => Vec::<Option<String>>::new(),
        "gybe_errors" => Vec::<Option<String>>::new(),
    ].unwrap()
}

pub async fn process_gpx_data(
    gpx_bytes: &[u8], 
    wind_service: Option<&WindService>,
    wind_sample_count: usize,
) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>)> {
    let reader = BufReader::new(Cursor::new(gpx_bytes));
    let gpx: Gpx = read(reader)?;
    let segment: &TrackSegment = &gpx.tracks[0].segments[0];
    
    let latitudes: Vec<f64> = segment.points.iter().map(|p| p.point().y()).collect();
    let longitudes: Vec<f64> = segment.points.iter().map(|p| p.point().x()).collect();
    let timestamps: Vec<Option<i64>> = segment.points.iter()
        .map(|point| get_time_millis(point.time)).collect();
    let wind: Vec<WindData> = if let Some(service) = wind_service {
        let points: Vec<(f64, f64, i64)> = segment.points.iter()
            .filter_map(|p| {
                Some((p.point().y(), p.point().x(), get_time_millis(p.time)?))
            })
            .collect();
        
        service.get_wind_interpolated(&points, wind_sample_count).await?
            .into_iter()
            .flatten()
            .collect()
    } else {
        vec![WindData { speed_ms: 0.0, direction_deg: 75.0 }; latitudes.len()]
    };

    let wind_azimuth: Vec<f64> = wind.iter().map(|p| p.direction_deg).collect();
    let wind_speed: Vec<f64> = wind.iter().map(|p| p.speed_ms).collect();

    let mut df = df![
        "latitude" => latitudes,
        "longitude" => longitudes,
        "timestamps_millis" => timestamps,
        "wind_azimuth" => wind_azimuth,
        "wind_speed" => wind_speed,
    ]?;

    df = smooth_with_kalman_eager(&df, 1e-4, 1e-1)?;

    let earth_radius: f64 = 6371000.0;
    
    let mut result_df = df
        .clone()
        .lazy()
        .drop_nulls(None)
        .with_columns([
            (col("latitude") * lit(PI / 180.0)).alias("latitude_rad"),
            (col("longitude") * lit(PI / 180.0)).alias("longitude_rad"),
        ])
        .with_columns([
            (col("latitude_rad") - col("latitude_rad").shift(lit(1))).alias("delta_latitude"),
            (col("longitude_rad") - col("longitude_rad").shift(lit(1))).alias("delta_longitude"),
            ((col("timestamps_millis") - col("timestamps_millis").shift(lit(1))) / lit(1000.0)).alias("delta_time_sec"),
        ])
        .with_columns([
            (
                (col("delta_latitude") / lit(2.0)).sin().pow(lit(2.0)) +
                col("latitude_rad").shift(lit(1)).cos() * 
                col("latitude_rad").cos() * 
                (col("delta_longitude") / lit(2.0)).sin().pow(lit(2.0))
            ).alias("haversine_a")
        ])
        .with_column(
            ((col("timestamps_millis") - col("timestamps_millis").shift(lit(1))) / lit(1000.0)).alias("timestamps_seconds_delta"),
        )
        .with_columns([
            (lit(2.0) * lit(earth_radius) * col("haversine_a").sqrt().arcsin()).alias("distance")
        ])
        .with_columns([
            (col("delta_longitude").sin().arctan2(
                col("latitude_rad").shift(lit(1)).cos() * col("latitude_rad").tan() -
                col("latitude_rad").sin() * col("delta_longitude").cos()
            )).alias("azimuth_rad"),
            (col("distance") / col("delta_time_sec") * lit(3.6)).alias("velocity"),
        ])
        .with_columns([
            ((col("azimuth_rad") * lit(180.0 / PI) + lit(360.0)) % lit(360.0)).alias("azimuth"),
        ]).collect()?;
        df = smooth_azimuth_with_kalman_eager(&result_df, 0.5, 0.8)?;

        result_df = df
        .clone()
        .lazy()
        .drop_nulls(None)
        .with_columns([
            (col("azimuth") - col("wind_azimuth")).alias("twa_raw"),
        ])
        .with_columns([
            when(col("twa_raw").gt(lit(180.0))).then(col("twa_raw") - lit(360.0))
            .when(col("twa_raw").lt(lit(-180.0))).then(col("twa_raw") + lit(360.0))
            .otherwise(col("twa_raw")).alias("twa"),
        ])
        .with_columns([
            col("twa").abs().alias("theta"),
        ])
        .with_column(
            (col("theta").cos() * col("velocity")).alias("vmg"),
        )
        .with_column(
            (col("azimuth") - col("azimuth").shift(lit(1))).alias("raw_heading_diff")
        )
        .with_column(
            when(col("raw_heading_diff").gt(lit(180.0)))
                .then(col("raw_heading_diff") - lit(360.0))
                .when(col("raw_heading_diff").lt(lit(-180.0)))
                .then(col("raw_heading_diff") + lit(360.0))
                .otherwise(col("raw_heading_diff"))
                .alias("heading_diff_normalized")
        )
        .with_column(
            (col("heading_diff_normalized") / col("timestamps_seconds_delta")).alias("yaw_rate")
        )
        .with_column(
            col("yaw_rate")
                .rolling_mean(RollingOptionsFixedWindow {
                    window_size: 5,
                    min_periods: 3,
                    ..Default::default()
                })
                .alias("yaw_rate_det")
        )
        .with_column(
            col("yaw_rate") - col("yaw_rate").shift(lit(1)).alias("yaw_acceleration")
        )
        .with_column(
            when(col("theta").lt_eq(lit(40))).then(lit("head_to_wind"))
            .otherwise(
                when(col("theta").lt_eq(lit(80))).then(lit("close"))
                .otherwise(
                    when(col("theta").lt_eq(lit(100))).then(lit("beam_reach"))
                    .otherwise(
                        when(col("theta").lt_eq(lit(170))).then(lit("broad_reach")).otherwise(
                            when(col("theta").lt_eq(lit(180))).then(lit("tail_to_wind")).otherwise(lit(NULL))
                        )
                    )
                )
            ).alias("point_of_sail")
        )
        .with_column(
            when(col("twa").lt_eq(lit(0))).then(lit("starboard")).otherwise(when(col("twa").gt(0)).then(lit("port")).otherwise(lit(NULL))).alias("tack")
        )
        .with_column(
            when(col("tack").eq(lit("port")).and(col("tack").shift(lit(1)).eq(lit("starboard"))))
            .then(lit(1))
            .otherwise(
                when(col("tack").eq(lit("starboard")).and(col("tack").shift(lit(1)).eq(lit("port"))))
                .then(lit(-1))
                .otherwise(0)
            ).alias("tack_change")
        )
        .with_column(
            when(col("yaw_rate_det").abs().gt_eq(lit(0.3)))
                .then(
                    when((col("yaw_rate_det") * col("tack_change")).lt(lit(0)))
                        .then(lit("gybe"))
                        .otherwise(
                            when((col("yaw_rate_det") * col("tack_change")).gt(lit(0)))
                                .then(lit("tack"))
                                .otherwise(lit(NULL))
                        )
                )
                .otherwise(lit(NULL))
                .alias("maneuver_center")
        )
        .with_column(
            when(col("maneuver_center").is_not_null())
            .then(
                when(col("yaw_rate_det").lt_eq(lit(0)))
                .then(
                    lit("right")
                )
                .otherwise(
                    lit("left")
                )
            )
            .otherwise(lit(NULL))
            .alias("direction")
        )
        .with_column(
            when(col("maneuver_center").is_not_null())
                .then(col("timestamps_millis"))
                .otherwise(lit(NULL))
                .alias("center_ts")
        )
        .with_column(
            col("center_ts")
                .fill_null(col("center_ts").shift(lit(1)))
                .alias("prev_c")
        )
        .reverse()
        .with_column(
            col("center_ts")
                .fill_null(col("center_ts").shift(lit(1)))
                .alias("next_c")
        )
        .reverse()
        .with_column(
            when(col("prev_c").is_null()).then(col("next_c"))
            .when(col("next_c").is_null()).then(col("prev_c"))
            .when(
                (col("timestamps_millis") - col("prev_c")).abs()
                .lt_eq((col("next_c") - col("timestamps_millis")).abs())
            )
            .then(col("prev_c"))
            .otherwise(col("next_c"))
            .alias("assigned_center")
        )
        .with_column(
            when(
                col("assigned_center").is_null()
                .or((col("timestamps_millis") - col("assigned_center")).abs().gt(lit(200_000)))
                .or(col("yaw_rate_det").is_null())
                .or(col("yaw_rate_det").abs().lt(lit(0.3)))
            )
            .then(lit(NULL))
            .otherwise(col("assigned_center"))
            .alias("maneuver_id")
        )
        .select([
            col("latitude"), col("longitude"), col("timestamps_millis"),
            col("velocity"), col("azimuth"), col("wind_azimuth"), col("wind_speed"),
            col("twa"), col("theta"), col("vmg"), col("yaw_rate"),
            col("point_of_sail"), col("tack"), col("maneuver_center"),
            col("direction"), col("maneuver_id")
        ])
        .collect()?;

    info!("Calculated\n");

    let seg_params = ManeuverSegmentParams {
        yaw_rate_threshold: 0.15,
        vmg_drop_threshold: 0.6,
        vmg_base_lookback: 25,
        max_consecutive_gaps: 2,
        max_expansion: 60,
        min_segment_length: 3,
        min_center_gap: 3,
    };

    result_df = segment_maneuvers_adaptive(&result_df, seg_params)?;
    result_df = add_tacking_id_column(&result_df, 60)?;
    let maneuvers_df = analyze_maneuvers(&result_df)?;
    let tacking_periods_df = analyze_tacking_periods(&result_df)?;
    let track_summary_df = analyze_track_summary(&result_df, &maneuvers_df)?;
    let mut track_buf = Vec::new();
    let mut maneuvers_buf = Vec::new();
    let mut tacking_periods_buf = Vec::new();
    let mut track_summary_buf = Vec::new();
    let mut track_writer = polars::io::csv::write::CsvWriter::new(&mut track_buf)
        .include_header(true)
        .with_separator(b',')
        .with_null_value("".into())
        .with_line_terminator("\n".into());

    let mut maneuvers_writer = polars::io::csv::write::CsvWriter::new(&mut maneuvers_buf)
        .include_header(true)
        .with_separator(b',')
        .with_null_value("".into())
        .with_line_terminator("\n".into());

    let mut tacking_periods_writer = polars::io::csv::write::CsvWriter::new(&mut tacking_periods_buf)
        .include_header(true)
        .with_separator(b',')
        .with_null_value("".into())
        .with_line_terminator("\n".into());

    let mut track_summary_writer = polars::io::csv::write::CsvWriter::new(&mut track_summary_buf)
        .include_header(true)
        .with_separator(b',')
        .with_null_value("".into())
        .with_line_terminator("\n".into());
    track_writer.finish(&mut result_df.clone())?;
    maneuvers_writer.finish(&mut maneuvers_df.clone())?;
    tacking_periods_writer.finish(&mut tacking_periods_df.clone())?;
    track_summary_writer.finish(&mut track_summary_df.clone())?;
    // if !maneuvers_buf.ends_with(b"\r\n") {
    //     maneuvers_buf.extend_from_slice(b"\r\n");
    // }
    //
    // if !track_buf.ends_with(b"\r\n") {
    //     track_buf.extend_from_slice(b"\r\n");
    // }
    


    
    // let pdf_bytes: Vec<u8> = reporter::generate_report(&result_df, &maneuvers_df, &track_summary_df)?;
    //
    // let debug_path = "./debug.pdf";
    // tokio::fs::write(debug_path, &pdf_bytes).await
    // .map_err(|e| anyhow::anyhow!("Failed to save intermediate PDF to {}: {}", debug_path, e))?;
    reporter::generate_hello_pdf()?;
    Ok((track_buf, maneuvers_buf, tacking_periods_buf, track_summary_buf))
}
