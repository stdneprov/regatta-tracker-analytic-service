use anyhow::{Result, anyhow};
use lapin::{
    options::*,
    types::{FieldTable},
    Connection, ConnectionProperties, BasicProperties, Consumer,
};
use futures_util::StreamExt;
use std::env;
use tracing::{info, error};
use serde::{Deserialize, Serialize};

use crate::processor::process_gpx_data;
use crate::s3_client::S3Service;
use crate::wind_api::WindService;

#[derive(Debug, Serialize, Deserialize, Clone, Copy)]
pub struct TaskMessage {
    pub n: i64,  // ID гонки
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NotificationMessage {
    pub n: i64,
    pub status: String,
    pub error: Option<String>,
}

pub struct Worker {
    channel: lapin::Channel,
    s3: S3Service,
    wind: WindService,
    tasks_queue: String,
    notifications_queue: String,
    notifications_exchange: String,
}

impl Worker {
    pub async fn new() -> Result<Self> {
        let uri = format!(
            "amqp://{}:{}@{}:5672/%2f",
            env::var("RABBITMQ_USER").unwrap_or_else(|_| "admin".into()),
            env::var("RABBITMQ_PASS").unwrap_or_else(|_| "admin123".into()),
            env::var("RABBITMQ_HOST").unwrap_or_else(|_| "rabbitmq".into()),
        );
        let tasks_queue = env::var("TASKS_QUEUE").unwrap_or_else(|_| "tasks_queue".into());
        let notifications_queue = env::var("NOTIFICATIONS_QUEUE").unwrap_or_else(|_| "notifications_queue".into());
        let notifications_exchange = env::var("NOTIFICATIONS_EXCHANGE").unwrap_or_else(|_| "notifications_exchange".into());
        let conn = Connection::connect(&uri, ConnectionProperties::default()).await?;
        let channel = conn.create_channel().await?;
        channel.basic_qos(1, BasicQosOptions::default()).await?;

        let region = env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".into());
        let endpoint = env::var("AWS_ENDPOINT_URL").ok();
        let s3 = S3Service::new(region, endpoint).await?;
        let wind = WindService::new();

        Ok(Self { channel, s3, wind, tasks_queue, notifications_queue, notifications_exchange })
    }

    pub async fn start(&self) -> Result<()> {
        let mut consumer: Consumer = self.channel
            .basic_consume(&self.tasks_queue, "gpx_worker", BasicConsumeOptions::default(), FieldTable::default())
            .await?;

        info!("Worker started");

        while let Some(delivery) = consumer.next().await {
            let delivery = delivery?;
            let task: TaskMessage = serde_json::from_slice(&delivery.data)?;
            let race_id = task.n;
            match self.handle_task(task).await {
                Ok(_) => {
                    delivery.ack(BasicAckOptions::default()).await?;
                    println!("Analytics for race {} done", race_id);
                }
                Err(e) => {
                    error!("Analytics for race {} failed: {:#}", race_id, e);
                    self.send_notification(task.n, false, Some(e.to_string())).await?;
                    delivery.reject(BasicRejectOptions { requeue: false }).await?;
                }
            }
        }
        Ok(())
    }

    fn extract_user_id(path: &str) -> Option<u64> {
        path.split('/')
            .last()?
            .strip_prefix("user_")?
            .strip_suffix(".gpx")?
            .parse::<u64>()
            .ok()
    }

    async fn handle_task(&self, task: TaskMessage) -> Result<()> {
        let input_bucket = "gpx-files";
        let csv_bucket = "csv-reports";
        let input_folder = format!("race_{}/", task.n);
        let pdf_bucket = "pdf-reports";

        let tracks = self.s3.list_file_keys(&input_bucket, &input_folder, false).await?;
        
        for track in tracks {
            let user_id = Self::extract_user_id(&track)
                .ok_or_else(|| anyhow!("Не удалось извлечь user_id из пути: {}", track))?;
            
            println!("Processing user_{}", user_id);
            println!("Downloading s3://{}/{}", input_bucket, track);
            
            let gpx_bytes = self.s3.download(&input_bucket, &track).await?;
                        
            println!("Processing with wind interpolation...");
            
            let (csv_track, csv_maneuvers, csv_tacking_periods, csv_track_summary, pdf_report) = process_gpx_data(
                &gpx_bytes,
                Some(&self.wind),
                20,
            ).await?;
            
            println!("Uploading result...");
            let track_key = format!("race_{}/track_{}.csv", task.n, user_id);
            let maneuvers_key = format!("race_{}/maneuvers_{}.csv", task.n, user_id);
            let tacking_periods_key = format!("race_{}/tacking_{}.csv", task.n, user_id);
            let track_summary_key = format!("race_{}/summary_{}.csv", task.n, user_id);
            let report_key = format!("race_{}/report_{}.pdf", task.n, user_id);


            
            self.s3.upload(&csv_bucket, &track_key, &csv_track, "text/csv").await?;
            self.s3.upload(&csv_bucket, &tacking_periods_key, &csv_tacking_periods, "text/csv").await?;
            self.s3.upload(&csv_bucket, &maneuvers_key, &csv_maneuvers, "text/csv").await?;
            self.s3.upload(&csv_bucket, &track_summary_key, &csv_track_summary, "text/csv").await?;
            self.s3.upload(&pdf_bucket, &report_key, &pdf_report, "application/pdf").await?;
        }
        
        self.send_notification(task.n, true, None).await?;
        Ok(())
    }

    async fn send_notification(
        &self,
        n: i64,
        success: bool,
        error: Option<String>,
    ) -> Result<()> {
        let msg = NotificationMessage {
            n: n,
            status: if success { "success".into() } else { "error".into() },
            error,
        };
        let body = serde_json::to_vec(&msg)?;
        
        self.channel
        .basic_publish(
            &self.notifications_exchange,
            &self.notifications_queue,
            BasicPublishOptions::default(),
            &body,
            BasicProperties::default()
                .with_delivery_mode(2)
                .with_correlation_id(n.to_string().into()),
        )
        .await?
        .await?;
        Ok(())
    }
}
