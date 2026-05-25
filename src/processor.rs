use anyhow::Result;
use polars::prelude::*;
use polars::lazy::dsl::col;
use std::io::{BufReader, Cursor};
use chrono::{DateTime, Utc};
use gpx::{read, Gpx, TrackSegment, Time};
use std::f64::consts::PI;
use std::path::Path;

use crate::wind_api::{WindData, WindService};
use crate::graph_plotter;
use crate::html_report;
use crate::pdf_generator;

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
    r: f64,
    initialized: bool,
}

impl AzimuthKalman {
    pub fn new(q: f64, r: f64) -> Self {
        Self { x: 0.0, p: 1.0, q, r, initialized: false }
    }

    #[inline]
    pub fn step(&mut self, measurement: Option<f64>) -> Option<f64> {
        match measurement {
            None => self.initialized.then_some(self.x),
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
    pub half_window: usize,
    pub min_apex_gap: usize,
    pub turn_snap_tolerance: usize,
    pub allow_fallback: bool,
}

impl Default for ManeuverSegmentParams {
    fn default() -> Self {
        Self {
            half_window: 5,
            min_apex_gap: 12,
            turn_snap_tolerance: 1,
            allow_fallback: true,
        }
    }
}

#[derive(Debug, Clone)]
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
    let turn_col = df.column("turn").ok().and_then(|c| c.i32().ok());

    let turn_indices: Vec<usize> = match turn_col {
        Some(tc) => tc
            .into_iter()
            .enumerate()
            .filter_map(|(i, v)| v.filter(|&x| x == 1).map(|_| i))
            .collect(),
        None => Vec::new(),
    };

    let mut aligned_centers: Vec<(usize, String)> = Vec::new();
    let mut turn_ptr = 0;
    let mut last_used_apex: Option<usize> = None;

    for (c_idx, val) in mc_col.into_iter().enumerate() {
        if let Some(t) = val {
            let mut used_apex: Option<usize> = None;
            
            if turn_ptr < turn_indices.len() {
                while turn_ptr + 1 < turn_indices.len()
                    && turn_indices[turn_ptr + 1] <= c_idx + params.turn_snap_tolerance
                {
                    turn_ptr += 1;
                }

                let t_idx = turn_indices[turn_ptr];
                let dist = (t_idx as isize - c_idx as isize).unsigned_abs();

                if dist <= params.turn_snap_tolerance {
                    if last_used_apex.map_or(true, |prev| t_idx - prev >= params.min_apex_gap) {
                        used_apex = Some(t_idx);
                    }
                }
            }

            let final_center = if let Some(apex) = used_apex {
                apex
            } else if params.allow_fallback {
                if last_used_apex.map_or(true, |prev| c_idx - prev >= params.min_apex_gap) {
                    c_idx
                } else {
                    continue;
                }
            } else {
                continue;
            };

            aligned_centers.push((final_center, t.to_string()));
            last_used_apex = Some(final_center);
        }
    }

    if aligned_centers.is_empty() {
        return add_null_columns(df, n);
    }

    let mut segments: Vec<Segment> = Vec::with_capacity(aligned_centers.len());
    for (center, m_type) in &aligned_centers {
        let start = center.saturating_sub(params.half_window);
        let end = (*center + params.half_window).min(n - 1);

        segments.push(Segment {
            start,
            end,
            center: *center,
            m_type: m_type.clone(),
        });
    }

    let mut maneuver_ids: Vec<Option<u32>> = vec![None; n];
    let mut maneuver_types: Vec<Option<String>> = vec![None; n];
    let mut next_id = 1u32;

    for seg in &segments {
        if seg.start > seg.end { continue; }

        let uid = next_id;
        next_id += 1;
        for i in seg.start..=seg.end {
            maneuver_ids[i] = Some(uid);
            maneuver_types[i] = Some(seg.m_type.clone());
        }
    }

    let mut df_out = df.clone();
    df_out.with_column(Series::new(PlSmallStr::from_static("maneuver_id"), maneuver_ids))?;
    df_out.with_column(Series::new(PlSmallStr::from_static("maneuver_segment_type"), maneuver_types))?;
    Ok(df_out)
}

fn add_null_columns(df: &DataFrame, n: usize) -> PolarsResult<DataFrame> {
    let mut df_out = df.clone();
    df_out.with_column(Series::new(PlSmallStr::from_static("maneuver_id"), vec![None::<u32>; n]))?;
    df_out.with_column(Series::new(PlSmallStr::from_static("maneuver_segment_type"), vec![None::<String>; n]))?;
    Ok(df_out)
}

#[derive(Debug, Clone)]
pub struct MarkArea {
    pub center: Option<(f64, f64)>, // (lat, lon) в радианах или градусах — как у тебя сейчас
    pub radius_m: Option<f64>,
}

fn mark_center(df: &DataFrame) -> Option<(f64, f64)> {
    if df.height() == 0 {
        return None;
    }

    let lat = df
        .column("lat_max_curvetive").ok()?
        .f64().ok()?
        .mean()?;

    let lon = df
        .column("lon_max_curvetive").ok()?
        .f64().ok()?
        .mean()?;

    Some((lat, lon))
}

fn compute_mark_validity(
    df: &DataFrame,
    center: Option<(f64, f64)>,
    earth_radius: f64,
) -> PolarsResult<(DataFrame, Option<f64>)> {

    let Some((lat_c, lon_c)) = center else {
        let out = df.clone().lazy()
            .select([
                col("maneuver_id"),
                lit(false).alias("valid_mark"),
            ])
            .collect()?;
        return Ok((out, None));
    };

    let df_dist = df.clone().lazy()
        .with_columns([
            (col("lat_max_curvetive") * lit(PI / 180.0)).alias("lat"),
            (col("lon_max_curvetive") * lit(PI / 180.0)).alias("lon"),
        ])
        .with_columns([
            (col("lat") - lit(lat_c.to_radians())).alias("dlat"),
            (col("lon") - lit(lon_c.to_radians())).alias("dlon"),
        ])
        .with_columns([
            (
                (col("dlat") / lit(2.0)).sin().pow(lit(2.0)) +
                lit(lat_c.to_radians()).cos() *
                col("lat").cos() *
                (col("dlon") / lit(2.0)).sin().pow(lit(2.0))
            ).alias("a")
        ])
        .with_column(
            (lit(2.0) * lit(earth_radius) * col("a").sqrt().arcsin())
                .alias("distance")
        )
        .collect()?;

    let radius = df_dist
        .column("distance")?
        .f64()?
        .quantile(0.8, QuantileMethod::Nearest)?;

    let out = df_dist.lazy()
        .with_column(
            col("distance").lt(lit(radius.unwrap_or(0.0))).alias("valid_mark")
        )
        .select([
            col("maneuver_id"),
            lit(true).alias("valid_mark"),
        ])
        .collect()?;

    Ok((out, radius))
}

pub fn analyze_maneuvers(
    result_df: &DataFrame,
) -> PolarsResult<(DataFrame, MarkArea, MarkArea)> {
    let n_total = result_df.height();
    if n_total == 0 {
        return Ok((
            DataFrame::empty(),
            MarkArea { center: None, radius_m: None },
            MarkArea { center: None, radius_m: None },
        ));
    }

    let earth_radius: f64 = 6371000.0;

    let df_idx = result_df.clone().lazy().with_row_index("row_idx", None).collect()?;

    let mut summary = df_idx
        .lazy()
        .filter(col("maneuver_id").is_not_null())
        .group_by([col("maneuver_id")])
        .agg([
            col("maneuver_segment_type").first().alias("maneuver_type"),
            col("row_idx").first().alias("maneuver_start"),
            col("row_idx").last().alias("maneuver_end"),
            col("latitude").get(col("curvetive").abs().arg_max()).alias("lat_max_curvetive"),
            col("longitude").get(col("curvetive").abs().arg_max()).alias("lon_max_curvetive"),
            (lit(1) / col("velocity").min()).alias("radius"),
            ((col("timestamps_millis").last() - col("timestamps_millis").first()) / lit(1000.0))
                .alias("maneuver_duration"),
            col("velocity").first().alias("entry_speed"),
            col("velocity").last().alias("exit_speed"),
            col("velocity").min().alias("min_speed"),
            col("twa").filter(col("twa").is_not_null()).first().alias("entry_twa"),
            col("twa").filter(col("twa").is_not_null()).last().alias("exit_twa"),
            col("theta").filter(col("theta").is_not_null()).first().alias("entry_theta"),
            col("wind_speed").first().alias("wind_speed_at_start"),
            col("vmg").first().alias("entry_vmg"),
            col("vmg").last().alias("exit_vmg"),
            col("vmg").min().alias("vmg_min"),
            col("azimuth").filter(col("azimuth").is_not_null()).first().alias("azimuth_start"),
            col("azimuth").filter(col("azimuth").is_not_null()).last().alias("azimuth_end"),
            col("yaw_rate").mean().alias("yaw_rate_avg"),
            col("velocity").mean().alias("speed_avg"),
            col("direction").filter(col("direction").is_not_null()).first().alias("direction"),
        ])
        .sort_by_exprs(
            [col("maneuver_id")],
            SortMultipleOptions::default().with_order_descending(false),
        )
        .with_column(
            when((col("azimuth_end") - col("azimuth_start")).gt(lit(180)))
            .then(
               col("azimuth_end") - col("azimuth_start") - lit(360.0)
            )
            .otherwise(
                when((col("azimuth_end") - col("azimuth_start")).lt(lit(-180)))
                .then(
                   col("azimuth_end") - col("azimuth_start") + lit(360.0)
                )
                .otherwise(
                    col("azimuth_end") - col("azimuth_start")
                )
            ).alias("azimuth_delta")
        )
        .with_column(
            (col("entry_speed") - col("exit_speed")).alias("speed_loss")
        )
        .with_column(
            (col("entry_vmg") - col("exit_vmg")).alias("vmg_loss")
        )
        .with_column(
            when(col("direction").eq(lit("right")))
            .then(lit("starboard"))
            .otherwise(lit("port")).alias("side")
        )
        .with_column(
            when(col("entry_speed").gt(lit(0.1)))
            .then(col("maneuver_duration") * (lit(1.0) - col("speed_avg") / col("entry_speed")))
            .otherwise(lit(0.0)).alias("time_loss")
        )
        .with_column(
            col("azimuth_delta").abs().gt(lit(100.0)).and(col("side").eq(lit("port"))).alias("is_mark_rounding")
        )
        .with_column(
            when(col("is_mark_rounding"))
            .then(
                when(col("entry_theta").lt_eq(90.0))
                .then(lit("windward"))
                .otherwise(lit("leeward"))
            )
            .otherwise(
                lit(NULL)
            ).alias("mark_type")
        )
        .with_column(
            when((col("speed_loss") * lit(2.5)).gt(lit(20.0)))
            .then(lit(20.0))
            .otherwise(col("speed_loss") * lit(2.5)).alias("speed_loss_fine")
        )
        .with_column(
            when((col("vmg_loss") * lit(3.0)).gt(lit(18.0)))
            .then(lit(18.0))
            .otherwise(col("vmg_loss") * lit(3.0)).alias("vmg_loss_fine")
        )
        .with_column(col("min_speed").lt(lit(1.5)).alias("is_stalled_tack"))
        .with_column(col("azimuth_delta").abs().gt(col("entry_twa") * lit(1.5) + lit(15.0)).alias("is_overshoot"))
        .with_column(col("yaw_rate_avg").abs().gt(2.0).alias("is_sail_tangle"))
        .collect()?;

    let n_maneuvers = summary.height();
    // if n_maneuvers == 0 {
    //     add_empty_maneuver_columns(&mut summary)?;
    //     return Ok(summary);
    // }

    let ts_orig = result_df.column("timestamps_millis")?.i64()?;
    let vel_orig = result_df.column("velocity")?.f64()?;

    let mut recovery_times = Vec::with_capacity(n_maneuvers);
    let mut error_codes_list = Vec::with_capacity(n_maneuvers);
    let mut success_flags = Vec::with_capacity(n_maneuvers);
    let mut scores = Vec::with_capacity(n_maneuvers);

    let mark_candidates = summary
        .clone()
        .lazy()
        .filter(col("is_mark_rounding"))
        .filter(col("mark_type").is_not_null())
        .select([
            col("maneuver_id"),
            col("mark_type"),
            col("lat_max_curvetive"),
            col("lon_max_curvetive"),
        ])
        .collect()?;

    let mut windward = mark_candidates
        .clone()
        .lazy()
        .filter(col("mark_type").eq(lit("windward")))
        .collect()?;

    let mut leeward = mark_candidates
        .clone()
        .lazy()
        .filter(col("mark_type").eq(lit("leeward")))
        .collect()?;

    let windward_center = mark_center(&windward);
    let leeward_center  = mark_center(&leeward);

    let (windward_valid, windward_radius_m) =
        compute_mark_validity(&windward, windward_center, earth_radius)?;

    let (leeward_valid, leeward_radius_m) =
        compute_mark_validity(&leeward, leeward_center, earth_radius)?;

    let mark_validity = concat(
        &[windward_valid.lazy(), leeward_valid.lazy()],
        UnionArgs::default(),
    )?;

    let windward_area = MarkArea {
        center: windward_center,
        radius_m: windward_radius_m,
    };

    let leeward_area = MarkArea {
        center: leeward_center,
        radius_m: leeward_radius_m,
    };
    
    summary = summary
    .lazy()
    .left_join(
        mark_validity.lazy(),
        col("maneuver_id"),
        col("maneuver_id"),
    )
    .with_columns([
        when(col("valid_mark").eq(lit(false)))
            .then(lit(false))
            .otherwise(col("is_mark_rounding"))
            .alias("is_mark_rounding"),

        when(col("valid_mark").eq(lit(false)))
            .then(lit(NULL))
            .otherwise(col("mark_type"))
            .alias("mark_type"),

        when(col("valid_mark").eq(lit(false)))
            .then(lit(NULL))
            .otherwise(col("lat_max_curvetive"))
            .alias("lat_max_curvetive"),

        when(col("valid_mark").eq(lit(false)))
            .then(lit(NULL))
            .otherwise(col("lon_max_curvetive"))
            .alias("lon_max_curvetive"),
    ])
    .collect()?;

    summary.drop_in_place("valid_mark")?;

    let starts = summary.column("maneuver_start")?.u32()?;
    let ends = summary.column("maneuver_end")?.u32()?;
    let durations = summary.column("maneuver_duration")?.f64()?;
    let entry_spd = summary.column("entry_speed")?.f64()?;
    let speed_loss_fines = summary.column("speed_loss_fine")?.f64()?;
    let vmg_loss_fines = summary.column("vmg_loss_fine")?.f64()?;
    let is_stalled_tacks = summary.column("is_stalled_tack")?.bool()?;
    let is_overshoots = summary.column("is_overshoot")?.bool()?;
    let is_sail_tangles = summary.column("is_sail_tangle")?.bool()?;
    let is_mark_roundings = summary.column("is_mark_rounding")?.bool()?;
    let radiuses = summary.column("radius")?.f64()?;

    for i in 0..n_maneuvers {
        let e_idx = ends.get(i).unwrap_or(0) as usize;
        let e_spd = entry_spd.get(i).unwrap_or(0.0);
        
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
    }

    // анализ ошибок и скорринг (согласовано с recommendation_for_error)
    for i in 0..n_maneuvers {
        let dur = durations.get(i).unwrap_or(0.0);
        let speed_loss_fine = speed_loss_fines.get(i).unwrap_or(0.0);
        let vmg_loss_fine = vmg_loss_fines.get(i).unwrap_or(0.0);
        let recovery_time = recovery_times[i];

        let is_overshoot = is_overshoots.get(i).unwrap_or(false);
        let is_stalled_tack = is_stalled_tacks.get(i).unwrap_or(false);
        let is_sail_tangle = is_sail_tangles.get(i).unwrap_or(false);
        let is_mark_rounding = is_mark_roundings.get(i).unwrap_or(false);
        let radius = radiuses.get(i).unwrap_or(0.0);

        let mut errors = Vec::new();


        if speed_loss_fine > 12.0 {
            errors.push("excessive_speed_loss");
        }

        // if vmg_loss_fine > 10.0 {
        //     errors.push("vmg_degradation");
        // }

        if recovery_time > dur * 1.3 {
            errors.push("late_recovery");
        }

        if is_sail_tangle {
            errors.push("jerky_execution");
        }

        // ===== ОГИБАНИЯ ЗНАКОВ =====
        if is_mark_rounding {
            if speed_loss_fine > 14.0 {
                errors.push("excessive_slowdown_rounding");
            }

            if radius < 6.0 {
                errors.push("tight_rounding");
            }

            if recovery_time > dur {
                errors.push("late_acceleration");
            }

            if recovery_time > dur * 1.5 {
                errors.push("poor_exit_acceleration");
            }
        }
        // ===== ОБЫЧНЫЕ МАНЁВРЫ =====
        else {
            if is_stalled_tack {
                errors.push("stalled_tack");
            }

            if is_overshoot {
                errors.push("overshoot");
            }

            if recovery_time > dur * 1.5 {
                errors.push("late_trim");
            }

            if is_sail_tangle {
                errors.push("sail_tangle");
            }
        }

        error_codes_list.push(errors.join(";"));
        success_flags.push(errors.is_empty());

        // ===== СКОРИНГ =====
        let mut score = 100.0;

        score -= speed_loss_fine;
        score -= vmg_loss_fine;
        score -= recovery_time.min(20.0) * 1.5;
        score -= errors.len() as f64 * 8.0;

        score = score.clamp(0.0, 100.0);
        scores.push(score);
    }

    summary.with_column(Series::new(PlSmallStr::from_static("recovery_time_sec"), recovery_times))?;
    summary.with_column(Series::new(PlSmallStr::from_static("error_codes"), error_codes_list))?;
    summary.with_column(Series::new(PlSmallStr::from_static("success_flag"), success_flags))?;
    summary.with_column(Series::new(PlSmallStr::from_static("score"), scores))?;
    
    summary = summary.clone().lazy()
    .select([
        col("maneuver_id"),
        col("maneuver_duration"),
        col("maneuver_type"),
        col("side"),
        col("mark_type"),
        col("entry_theta"),
        col("maneuver_start"),
        col("maneuver_end"),
        col("entry_speed"),
        col("exit_speed"),
        col("min_speed"),
        col("azimuth_start"),
        col("azimuth_end"),
        col("entry_twa"),
        col("exit_twa"),
        col("recovery_time_sec"),
        col("wind_speed_at_start"),
        col("success_flag"),
        col("error_codes"),
        col("vmg_loss"),
        col("speed_loss"),
        col("azimuth_delta"),
        col("yaw_rate_avg"),
        col("score"),
        col("time_loss"),
    ]).collect()?;

    Ok((summary, windward_area, leeward_area))
}

pub fn add_tacking_id_column(
    df: &DataFrame,
    max_gap_rows: usize,
) -> PolarsResult<DataFrame> {
    let n = df.height();
    if n == 0 {
        return add_null_tacking_column(df);
    }

    let seg_types = df.column("maneuver_segment_type")?.str()?;
    
    let tack_rows: Vec<usize> = seg_types
        .into_iter()
        .enumerate()
        .filter_map(|(i, val)| val.filter(|v| *v == "tack").map(|_| i))
        .collect();
    
    if tack_rows.is_empty() {
        return add_null_tacking_column(df);
    }

    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut current_group = vec![tack_rows[0]];
    
    for &idx in tack_rows.iter().skip(1) {
        let prev = *current_group.last().unwrap();
        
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

    let mut tacking_ids: Vec<Option<u32>> = vec![None; n];
    
    for (leg_id, group) in groups.iter().enumerate() {
        if group.is_empty() { continue; }
        
        let leg_num = (leg_id + 1) as u32;
        let start = *group.first().unwrap();
        let end = *group.last().unwrap();
        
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

    let summary = df_tacking
        .lazy()
        .group_by([col("tacking_id")])
        .agg([
            col("row_idx").first().alias("tacking_start"),
            col("row_idx").last().alias("tacking_end"),
            ((col("timestamps_millis").last() - col("timestamps_millis").first()).cast(DataType::Float64) / lit(1000.0))
                .alias("tacking_duration"),
            
            col("vmg").mean().alias("vmg_avg"),
            col("velocity").mean().alias("speed_avg"),
            
            col("maneuver_segment_type")
                .filter(col("maneuver_segment_type").eq(lit("tack")))
                .count()
                .cast(DataType::UInt32)
                .alias("tack_count"),
            
            col("twa").abs().mean().alias("attack_angle"),
            
            col("velocity").sum().alias("total_speed_sum"),
            col("vmg").sum().alias("total_vmg_sum"),
            col("timestamps_millis").count().alias("point_count"),
        ])
        .collect()?;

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
            
            let loss = ((spd - vmg) / cnt).max(0.0) / tacks;
            Some(loss)
        })
        .collect();
    
    result.drop_in_place("total_speed_sum")?;
    result.drop_in_place("total_vmg_sum")?;
    result.drop_in_place("point_count")?;
    
    result.with_column(Series::new(
        PlSmallStr::from_static("distance_loss_per_tack"),
        distance_loss,
    ))?;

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

pub fn analyze_track_summary(
    track_df: &DataFrame,
    maneuvers_df: &DataFrame,
) -> PolarsResult<DataFrame> {
    if track_df.height() == 0 {
        return Ok(empty_track_summary());
    }

    let timestamps = track_df.column("timestamps_millis")?.i64()?;
    let velocity = track_df.column("velocity")?.f64()?;
    let vmg = track_df.column("vmg")?.f64()?;
    let latitude = track_df.column("latitude")?.f64()?;
    let longitude = track_df.column("longitude")?.f64()?;
    
    let start_ts = timestamps.iter().flatten().min().unwrap_or(0);
    let end_ts = timestamps.iter().flatten().max().unwrap_or(0);
    let elapsed_time = ((end_ts - start_ts) as f64 / 1000.0).max(0.0);
    
    let speed_avg = velocity.mean().unwrap_or(0.0);
    let vmg_avg = vmg.mean().unwrap_or(0.0);
    
    let mut speed_vals: Vec<f64> = velocity.into_iter().flatten().collect();
    let mut vmg_vals: Vec<f64> = vmg.into_iter().flatten().collect();
    speed_vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
    vmg_vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let speed_mean = if speed_vals.is_empty() { 0.0 } else { speed_vals[speed_vals.len() / 2] };
    let vmg_mean = if vmg_vals.is_empty() { 0.0 } else { vmg_vals[vmg_vals.len() / 2] };
    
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
    
    let summary = df![
        "ellapsed_time" => vec![elapsed_time],
        "lost_on_maneuvers" => vec![lost_on_maneuvers],
        "speed_avg" => vec![speed_avg],
        "vmg_avg" => vec![vmg_avg],
        "speed_mean" => vec![speed_mean],
        "vmg_mean" => vec![vmg_mean],
        "path" => vec![path],
        "distance" => vec![total_distance],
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
) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>)> {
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
        .sort_by_exprs(
            [col("timestamps_millis")],
            SortMultipleOptions::default().with_order_descending(false),
        )
        .with_column(
            when(col("wind_azimuth").gt_eq(lit(180.0)))
            .then(
                col("wind_azimuth") - lit(180.0)
            )
            .otherwise(
                col("wind_azimuth") + lit(180.0)
            ).alias("wind_azimuth")
        )
        .with_columns([
            (col("latitude") * lit(PI / 180.0)).alias("latitude_rad"),
            (col("longitude") * lit(PI / 180.0)).alias("longitude_rad"),
        ])
        .with_columns([
            (col("latitude_rad") - col("latitude_rad").shift(lit(1))).alias("delta_latitude"),
            (col("longitude_rad") - col("longitude_rad").shift(lit(1))).alias("delta_longitude"),
            ((col("timestamps_millis") - col("timestamps_millis").shift(lit(1))) / lit(1000.0)).alias("dt"),
        ])
        .with_columns([
            (
                (col("delta_latitude") / lit(2.0)).sin().pow(lit(2.0)) +
                col("latitude_rad").shift(lit(1)).cos() * 
                col("latitude_rad").cos() * 
                (col("delta_longitude") / lit(2.0)).sin().pow(lit(2.0))
            ).alias("haversine_a")
        ])
        .with_columns([
            (lit(2.0) * lit(earth_radius) * col("haversine_a").sqrt().arcsin()).alias("distance")
        ])
        .with_columns([
            (col("delta_longitude").sin().arctan2(
                col("latitude_rad").shift(lit(1)).cos() * col("latitude_rad").tan() -
                col("latitude_rad").sin() * col("delta_longitude").cos()
            )).alias("azimuth_rad"),
            (col("distance") / col("dt") * lit(3.6)).alias("velocity"),
        ])
        .with_columns([
            ((col("azimuth_rad") * lit(180.0 / PI) + lit(360.0)) % lit(360.0)).alias("azimuth"),
        ])
        // .collect()?;
        // df = smooth_azimuth_with_kalman_eager(&result_df, 0.5, 0.8)?;
        //
        // result_df = df
        // .clone()
        // .lazy()
        // .drop_nulls(None)
        .with_columns([
            (col("wind_azimuth") - col("azimuth")).alias("twa_raw"),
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
            (col("heading_diff_normalized") / col("dt")).alias("yaw_rate")
        )
        .collect()?
        .lazy()
        .with_column(
            (col("yaw_rate") / col("velocity")).alias("curvetive")
        )
        .with_column(
            when(col("curvetive").shift(lit(1)).is_null())
            .then(lit(NULL))
            .otherwise(
                when((col("curvetive") - col("curvetive").shift(lit(1))).gt_eq(lit(0.0)))
                .then(lit(1))
                .otherwise(lit(-1))
            ).alias("curvetive_delta_sign")
        )
        .with_column(
            when(col("curvetive_delta_sign").shift(lit(1)).is_null())
            .then(lit(NULL))
            .otherwise(
                when(col("curvetive_delta_sign").neq(col("curvetive_delta_sign").shift(lit(1))))
                .then(lit(1))
                .otherwise(lit(NULL))
            ).alias("turn")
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
            when(col("twa").gt(lit(0))).then(lit("starboard")).otherwise(when(col("twa").lt(0)).then(lit("port")).otherwise(lit(NULL))).alias("tack")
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
            when(col("yaw_rate").abs().gt_eq(lit(0.05)))
                .then(
                    when((col("yaw_rate") * col("tack_change")).lt(lit(0)))
                        .then(lit("gybe"))
                        .otherwise(
                            when((col("yaw_rate") * col("tack_change")).gt(lit(0)))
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
                when(col("yaw_rate").gt_eq(lit(0)))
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
            (col("velocity") * lit(1.943844)).alias("velocity")
        )
        .with_column(
            (col("vmg") * lit(1.943844)).alias("vmg")
        )
        .select([
            col("latitude"), col("longitude"), col("timestamps_millis"), col("dt"),
            col("velocity"), col("azimuth"), col("wind_azimuth"), col("wind_speed"),
            col("twa"), col("theta"), col("vmg"), col("heading_diff_normalized"), col("yaw_rate"), col("curvetive"), col("turn"),
            col("point_of_sail"), col("tack"), col("maneuver_center"),
            col("direction")
        ])
        .collect()?;

    println!("Calculated\n");

    let seg_params = ManeuverSegmentParams {
        half_window: 5,
        min_apex_gap: 12,
        turn_snap_tolerance: 1,
        allow_fallback: true,
    };

    result_df = segment_maneuvers_adaptive(&result_df, seg_params)?;
    result_df = add_tacking_id_column(&result_df, 60)?;
    let (maneuvers_df, windward, leeward) = analyze_maneuvers(&result_df)?;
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

    println!("Graph plotting...");
    graph_plotter::generate_all_plots(
        &result_df.clone(),
        &maneuvers_df.clone(),
        (windward.center, windward.radius_m), (leeward.center, leeward.radius_m),
        Path::new("output/plots"),
    )?;

    println!("HTML generation...");
    html_report::generate_report_from_dataframes(&maneuvers_df.clone(), &track_summary_df.clone(), Path::new("output/plots"))?;
    println!("PDF generation...");
    let pdf: Vec<u8> = pdf_generator::generate_pdf_from_html(
        "output/plots/report.html",
        "output/plots/report.pdf",
    )?;

    tokio::fs::remove_dir_all("output").await?;

    Ok((track_buf, maneuvers_buf, tacking_periods_buf, track_summary_buf, pdf))
}
