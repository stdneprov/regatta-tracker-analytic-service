// src/wind_api.rs
use anyhow::{Result, Context};
use chrono::{NaiveDateTime, Utc, TimeZone, Timelike};  // ← важные трейты
use lru::LruCache;
use reqwest::Client;
use serde::Deserialize;
use std::num::NonZeroUsize;
use std::sync::Mutex;
use once_cell::sync::Lazy;

// === Структуры ответа ===
#[derive(Debug, Deserialize)]
pub struct OpenMeteoResponse {
    pub hourly: HourlyData,
}

#[derive(Debug, Deserialize)]
pub struct HourlyData {
    pub time: Vec<String>,              // ["2026-03-08T00:00", ...]
    pub wind_speed_10m: Vec<f64>,       // км/ч
    pub wind_direction_10m: Vec<f64>,   // градусы
}

// === Кэш ===
static WIND_CACHE: Lazy<Mutex<LruCache<String, WindSample>>> = Lazy::new(|| {
    Mutex::new(LruCache::new(NonZeroUsize::new(500).unwrap()))
});

#[derive(Debug, Clone, Copy)]
pub struct WindSample {
    pub speed_ms: f64,       // м/с
    pub direction_deg: f64,  // градусы
}

#[derive(Debug, Clone)]
pub struct WindData {
    pub speed_ms: f64,
    pub direction_deg: f64,
}

pub struct WindService {
    client: Client,
}

impl WindService {
    pub fn new() -> Self {
        Self {
            client: Client::builder()
                .user_agent("gpx-processor/0.1")
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("Failed to create HTTP client"),
        }
    }

    /// Запрос ветра для одной точки
    async fn fetch_wind(&self, lat: f64, lon: f64, timestamp_millis: i64) -> Result<Option<WindSample>> {
        // Кэш-ключ
        let dt = Utc.timestamp_millis_opt(timestamp_millis)
            .single()
            .expect("Invalid timestamp");
        let date = dt.date_naive();
        let cache_key = format!("{:.2},{:.2},{}", lat, lon, date);
        
        if let Some(cached) = WIND_CACHE.lock().unwrap().get(&cache_key) {
            return Ok(Some(*cached));
        }

        // Запрос к API
        let url = format!(
            "https://archive-api.open-meteo.com/v1/era5?\
             latitude={}&longitude={}&\
             hourly=wind_speed_10m,wind_direction_10m&\
             start_date={}&end_date={}&timezone=GMT",
            lat, lon, date, date
        );

        let response: OpenMeteoResponse = self.client
            .get(&url)
            .send()
            .await
            .context("HTTP request failed")?
            .error_for_status()
            .with_context(|| format!("API error: {}", url))?
            .json()
            .await
            .context("Failed to parse JSON response")?;  // ← явный контекст для вывода типа

        // Ищем ближайший час
        let target_dt = Utc.timestamp_millis_opt(timestamp_millis)
            .single()
            .expect("Invalid timestamp");
        let target_hour = target_dt.hour();  // ← Timelike::hour()
        
        for (i, time_str) in response.hourly.time.iter().enumerate() {
            // Парсим "2026-03-08T10:00"
            if let Ok(hour_dt) = NaiveDateTime::parse_from_str(time_str, "%Y-%m-%dT%H:%M") {
                if hour_dt.hour() == target_hour && hour_dt.date() == target_dt.date_naive() {
                    let sample = WindSample {
                        speed_ms: response.hourly.wind_speed_10m[i] / 3.6,  // км/ч → м/с
                        direction_deg: response.hourly.wind_direction_10m[i],
                    };
                    WIND_CACHE.lock().unwrap().put(cache_key, sample);
                    return Ok(Some(sample));
                }
            }
        }
        Ok(None)
    }

    /// Сэмплинг + интерполяция
    pub async fn get_wind_interpolated(
        &self,
        track_points: &[(f64, f64, i64)],
        sample_count: usize,
    ) -> Result<Vec<Option<WindData>>> {
        if track_points.is_empty() {
            return Ok(Vec::new());
        }

        let sample_indices = self.select_sample_indices(track_points, sample_count);
        
        let mut samples: Vec<Option<WindSample>> = Vec::with_capacity(sample_indices.len());
        for &idx in &sample_indices {
            let (lat, lon, ts) = track_points[idx];
            let wind = self.fetch_wind(lat, lon, ts).await?;
            samples.push(wind);
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        }

        let result = self.interpolate_for_all(track_points, &sample_indices, &samples);
        Ok(result)
    }

    fn select_sample_indices(&self, points: &[(f64, f64, i64)], count: usize) -> Vec<usize> {
        if points.is_empty() { return Vec::new(); }
        let n = points.len();
        if n <= count { return (0..n).collect(); }
        
        let mut indices = Vec::with_capacity(count);
        indices.push(0);
        for i in 1..count - 1 {
            indices.push((i * n) / count);
        }
        indices.push(n - 1);
        indices
    }

    fn interpolate_for_all(
        &self,
        points: &[(f64, f64, i64)],
        sample_indices: &[usize],
        samples: &[Option<WindSample>],
    ) -> Vec<Option<WindData>> {
        let mut result = Vec::with_capacity(points.len());
        for &(_, _, point_ts) in points.iter() {  // ← _point_idx
            let wind = self.interpolate_point(point_ts, points, sample_indices, samples);
            result.push(wind);
        }
        result
    }

    fn interpolate_point(
        &self,
        target_ts: i64,
        points: &[(f64, f64, i64)],
        sample_indices: &[usize],
        samples: &[Option<WindSample>],
    ) -> Option<WindData> {
        let mut left: Option<(i64, f64, f64)> = None;
        let mut right: Option<(i64, f64, f64)> = None;
        
        for (&idx, sample) in sample_indices.iter().zip(samples.iter()) {
            if let Some(s) = sample {
                let ts = points[idx].2;
                if ts <= target_ts {
                    if left.is_none() || ts > left.unwrap().0 {
                        left = Some((ts, s.speed_ms, s.direction_deg));
                    }
                } else {
                    if right.is_none() || ts < right.unwrap().0 {
                        right = Some((ts, s.speed_ms, s.direction_deg));
                    }
                }
            }
        }
        
        match (left, right) {
            (Some((t0, s0, d0)), Some((t1, s1, d1))) => {
                if t0 == t1 {
                    Some(WindData { speed_ms: s0, direction_deg: d0 })
                } else {
                    let alpha = (target_ts - t0) as f64 / (t1 - t0) as f64;
                    let speed = s0 + alpha * (s1 - s0);
                    let direction = self.interpolate_angle(d0, d1, alpha);
                    Some(WindData { speed_ms: speed, direction_deg: direction })
                }
            }
            (Some((_, s, d)), None) => Some(WindData { speed_ms: s, direction_deg: d }),
            (None, Some((_, s, d))) => Some(WindData { speed_ms: s, direction_deg: d }),
            (None, None) => None,
        }
    }

    fn interpolate_angle(&self, a0: f64, a1: f64, t: f64) -> f64 {
        let mut diff = a1 - a0;
        if diff > 180.0 { diff -= 360.0; }
        else if diff < -180.0 { diff += 360.0; }
        (a0 + t * diff + 360.0) % 360.0  // ← убрали лишние скобки
    }
}
