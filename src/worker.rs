use anyhow::{Result, anyhow};
use lapin::{
    options::*,
    types::{FieldTable, ShortString},
    Connection, ConnectionProperties, BasicProperties, Consumer,
};
use futures_util::StreamExt;
use std::env;
use tracing::{info, error};
use serde::{Deserialize, Serialize};

use crate::processor::process_gpx_data;
use crate::s3_client::S3Service;
use crate::wind_api::WindService;

#[derive(Debug, Serialize, Deserialize)]
pub struct TaskMessage {
    pub n: i64,  // ID гонки
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NotificationMessage {
    pub task_id: String,      // ← ИСПРАВЛЕНО: строковый ID для корреляции
    pub status: String,
    pub output_s3_key: Option<String>,
    pub error: Option<String>,
}

pub struct Worker {
    channel: lapin::Channel,
    s3: S3Service,
    wind: WindService,
}

impl Worker {
    pub async fn new() -> Result<Self> {
        let uri = format!(
            "amqp://{}:{}@{}:5672/%2f",
            env::var("RABBITMQ_USER").unwrap_or_else(|_| "admin".into()),
            env::var("RABBITMQ_PASS").unwrap_or_else(|_| "admin123".into()),
            env::var("RABBITMQ_HOST").unwrap_or_else(|_| "rabbitmq".into()),
        );
        let conn = Connection::connect(&uri, ConnectionProperties::default()).await?;
        let channel = conn.create_channel().await?;
        channel.basic_qos(1, BasicQosOptions::default()).await?;

        let region = env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".into());
        let endpoint = env::var("AWS_ENDPOINT_URL").ok();
        let s3 = S3Service::new(region, endpoint).await?;
        let wind = WindService::new();

        Ok(Self { channel, s3, wind })
    }

    pub async fn start(&self) -> Result<()> {
        let mut consumer: Consumer = self.channel
            .basic_consume("tasks_queue", "gpx_worker", BasicConsumeOptions::default(), FieldTable::default())
            .await?;

        info!("Worker started");

        while let Some(delivery) = consumer.next().await {
            let delivery = delivery?;
            let task_id: String = delivery.properties.correlation_id()
                .as_ref()
                .map(|s: &ShortString| s.to_string())
                .unwrap_or_else(|| "unknown".into());

            match self.handle_task(&delivery.data, &task_id).await {
                Ok(_) => {
                    delivery.ack(BasicAckOptions::default()).await?;
                    info!("✓ Task {} done", task_id);
                }
                Err(e) => {
                    error!("✗ Task {} failed: {:#}", task_id, e);
                    self.send_notification(&task_id, false, None, Some(e.to_string())).await?;
                    delivery.reject(BasicRejectOptions { requeue: false }).await?;
                }
            }
        }
        Ok(())
    }

    /// Извлекает user_id из пути вида "race_123/user_456.gpx"
    fn extract_user_id(path: &str) -> Option<u64> {
        path.split('/')
            .last()?                    // "user_456.gpx"
            .strip_prefix("user_")?     // "456.gpx"
            .strip_suffix(".gpx")?      // "456"
            .parse::<u64>()             // 456
            .ok()
    }

    async fn handle_task(&self, payload: &[u8], task_id: &str) -> Result<()> {
        let task: TaskMessage = serde_json::from_slice(payload)?;
        let input_bucket = "gpx-files";
        let output_bucket = "csv-reports";
        let input_folder = format!("race_{}/", task.n);

        // 🔑 ИСПРАВЛЕНО: await + ? для Result<Vec<String>>
        let tracks = self.s3.list_file_keys(&input_bucket, &input_folder, false).await?;
        
        for track in tracks {
            let user_id = Self::extract_user_id(&track)
                .ok_or_else(|| anyhow!("Не удалось извлечь user_id из пути: {}", track))?;
            
            info!("Processing user_{}", user_id);
            info!("Downloading s3://{}/{}", input_bucket, track);
            
            let gpx_bytes = self.s3.download(&input_bucket, &track).await?;
                        
            info!("Processing with wind interpolation...");
            
            // process_gpx_data возвращает (String, String) с CSV-данными
            let (csv_track, csv_maneuvers, csv_tacking_periods, csv_track_summary) = process_gpx_data(
                &gpx_bytes,
                Some(&self.wind),
                20,
            ).await?;
            
            info!("Uploading result...");
            let track_key = format!("race_{}/track_{}.csv", task.n, user_id);
            let maneuvers_key = format!("race_{}/maneuvers_{}.csv", task.n, user_id);
            let tacking_periods_key = format!("race_{}/tacking_{}.csv", task.n, user_id);
            let track_summary_key = format!("race_{}/summary_{}.csv", task.n, user_id);

            
            self.s3.upload(&output_bucket, &track_key, &csv_track, "text/csv").await?;
            self.s3.upload(&output_bucket, &tacking_periods_key, &csv_tacking_periods, "text/csv").await?;
            self.s3.upload(&output_bucket, &maneuvers_key, &csv_maneuvers, "text/csv").await?;
            self.s3.upload(&output_bucket, &track_summary_key, &csv_track_summary, "text/csv").await?;

        }
        
        // Уведомление об успешном завершении всей задачи (после обработки всех треков)
        self.send_notification(task_id, true, None, None).await?;
        Ok(())
    }

    async fn send_notification(
        &self,
        task_id: &str,
        success: bool,
        output_key: Option<String>,
        error: Option<String>,
    ) -> Result<()> {
        let msg = NotificationMessage {
            task_id: task_id.to_string(),  // ← ИСПРАВЛЕНО: строка для корреляции
            status: if success { "success".into() } else { "error".into() },
            output_s3_key: output_key,
            error,
        };
        let body = serde_json::to_vec(&msg)?;
        
        self.channel
            .basic_publish(
                "notifications_exchange",
                "",
                BasicPublishOptions::default(),
                &body,
                BasicProperties::default()
                    .with_delivery_mode(2)  // persistent
                    .with_correlation_id(task_id.into()),
            )
            .await?
            .await?;  // confirm publish
        Ok(())
    }
}
