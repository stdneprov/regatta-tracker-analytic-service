use anyhow::Result;
use aws_sdk_s3::{Client, primitives::ByteStream};
use aws_config::{defaults, BehaviorVersion, Region};
use bytes::Bytes;

pub struct S3Service {
    client: Client,
}

impl S3Service {
    pub async fn new(region: String, endpoint: Option<String>) -> Result<Self> {
        // 1. Загружаем общую конфигурацию
        let sdk_config = defaults(BehaviorVersion::latest())
            .region(Region::new(region))
            .load()
            .await;
        
        // 2. Создаём S3-конфиг через Builder::from()
        let s3_config = if let Some(endpoint_url) = endpoint {
            // С кастомным endpoint + path-style (для MinIO/LocalStack)
            aws_sdk_s3::config::Builder::from(&sdk_config)
                .endpoint_url(endpoint_url)
                .force_path_style(true)
                .build()
        } else {
            // Стандартный режим (AWS S3)
            aws_sdk_s3::config::Builder::from(&sdk_config)
                .build()
        };
        
        let client = Client::from_conf(s3_config);
        Ok(Self { client })
    }

    pub async fn download(&self, bucket: &str, key: &str) -> Result<Vec<u8>> {
        let resp = self.client.get_object().bucket(bucket).key(key).send().await?;
        Ok(resp.body.collect().await?.into_bytes().to_vec())
    }

    pub async fn upload(&self, bucket: &str, key: &str, data: &[u8], content_type: &str) -> Result<()> {
    let filename = key.split('/').last().unwrap_or("file.csv");
    let content_disposition = format!("attachment; filename=\"{}\"", filename);

    self.client.put_object()
        .bucket(bucket)
        .key(key)
        .body(ByteStream::from(Bytes::copy_from_slice(data)))
        .content_type(content_type)
        .content_length(data.len() as i64)
        .content_disposition(content_disposition)
        .send()
        .await?;
        
    Ok(())
}

    pub async fn list_file_keys(
        &self,
        bucket: &str,
        prefix: &str,
        recursive: bool,
    ) -> Result<Vec<String>> {
        let mut req = self.client.list_objects_v2().bucket(bucket).prefix(prefix);
        
        if !recursive {
            req = req.delimiter("/");
        }

        let mut paginator = req.into_paginator().send();
        let mut keys = Vec::new();

        while let Some(result) = paginator.next().await {
            let output = result?;
            for obj in output.contents() {
                if let Some(key) = obj.key() {
                    keys.push(key.to_string());
                }
            }
        }

        Ok(keys)
    }
}
