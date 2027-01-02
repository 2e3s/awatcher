use super::config::{Config, FilterResult};
use crate::watchers::idle::Status;
use anyhow::Context;
use aw_client_rust::{
    queue::{default_queue_path, RequestQueue},
    AwClient, Event as AwEvent,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;

#[cfg(test)]
mod tests;

pub struct ReportClient {
    pub client: AwClient,
    pub config: Config,
    queue: Option<RequestQueue>,
    idle_bucket_name: String,
    active_window_bucket_name: String,
}

impl ReportClient {
    pub async fn new(config: Config) -> anyhow::Result<Self, Box<dyn Error>> {
        let client = AwClient::new_with_api_key(
            &config.client_host(),
            config.port,
            "awatcher",
            config.api_key.clone(),
        )?;

        let hostname = gethostname::gethostname().into_string().unwrap();
        let idle_bucket_name = format!("aw-watcher-afk_{hostname}");
        let active_window_bucket_name = format!("aw-watcher-window_{hostname}");
        let queue = if config.no_server {
            None
        } else {
            // Keep pending activity for different servers and testing ports separate.
            let path = queue_path(client.baseurl.host_str().unwrap(), config.port)?;
            let queue = client
                .request_queue_at(path)
                .context("Failed to open the heartbeat queue")?;
            queue.register_bucket(&idle_bucket_name, "afkstatus");
            queue.register_bucket(&active_window_bucket_name, "currentwindow");
            Some(queue)
        };

        Ok(Self {
            client,
            config,
            queue,
            idle_bucket_name,
            active_window_bucket_name,
        })
    }

    /// Persist the last merged samples before the watcher tasks are stopped.
    pub fn flush(&self) -> anyhow::Result<()> {
        if let Some(queue) = &self.queue {
            queue
                .flush()
                .context("Failed to flush the heartbeat queue")?;
        }
        Ok(())
    }

    pub async fn ping(
        &self,
        is_idle: bool,
        timestamp: DateTime<Utc>,
        duration: TimeDelta,
    ) -> anyhow::Result<()> {
        let mut data = Map::new();
        data.insert(
            "status".to_string(),
            Value::String((if is_idle { "afk" } else { "not-afk" }).to_string()),
        );

        let event = AwEvent {
            id: None,
            timestamp,
            duration,
            data,
        };

        if let Some(queue) = &self.queue {
            let pulsetime = (self.config.idle_timeout + self.config.poll_time_idle).num_seconds();
            queue
                .heartbeat(&self.idle_bucket_name, &event, pulsetime as f64)
                .context("Failed to queue heartbeat")?;
        }
        Ok(())
    }

    pub async fn send_active_window(&self, app_id: &str, title: &str) -> anyhow::Result<()> {
        self.send_active_window_with_extra(app_id, title, None)
            .await
    }

    pub async fn send_active_window_with_extra(
        &self,
        app_id: &str,
        title: &str,
        extra_data: Option<HashMap<String, String>>,
    ) -> anyhow::Result<()> {
        let mut data = Map::new();

        if let Some((inserted_app_id, inserted_title)) = self.get_filtered_data(app_id, title) {
            trace!("Reporting app_id: {inserted_app_id}, title: {inserted_title}");

            data.insert("app".to_string(), Value::String(inserted_app_id));
            data.insert("title".to_string(), Value::String(inserted_title));

            if let Some(extra) = extra_data {
                for (key, value) in extra {
                    data.insert(key, Value::String(value));
                }
            }
        } else {
            return Ok(());
        }

        let event = AwEvent {
            id: None,
            timestamp: Utc::now(),
            duration: TimeDelta::zero(),
            data,
        };

        if let Some(queue) = &self.queue {
            let interval_margin = self.config.poll_time_window.num_seconds() + 1;
            queue
                .heartbeat(
                    &self.active_window_bucket_name,
                    &event,
                    interval_margin as f64,
                )
                .context("Failed to queue heartbeat for active window")?;
        }
        Ok(())
    }

    fn get_filtered_data(&self, app_id: &str, title: &str) -> Option<(String, String)> {
        let filter_result = self.config.match_window_data(app_id, title);
        match filter_result {
            FilterResult::Replace(replacement) => {
                let app_id = if let Some(replace_app_id) = replacement.replace_app_id {
                    trace!("Replacing app_id by {replace_app_id}");
                    replace_app_id
                } else {
                    app_id.to_string()
                };
                let title = if let Some(replace_title) = replacement.replace_title {
                    trace!("Replacing title by {replace_title}");
                    replace_title
                } else {
                    title.to_string()
                };

                Some((app_id, title))
            }
            FilterResult::Match => {
                trace!("Matched a filter, not reported");
                None
            }
            FilterResult::Skip => Some((app_id.to_string(), title.to_string())),
        }
    }

    pub async fn handle_idle_status(&self, status: Status) -> anyhow::Result<()> {
        match status {
            Status::Idle {
                changed,
                last_input_time,
                duration,
            } => self.idle(changed, last_input_time, duration).await,
            Status::Active {
                changed,
                last_input_time,
            } => self.non_idle(changed, last_input_time).await,
        }
    }

    async fn idle(
        &self,
        changed: bool,
        last_input_time: DateTime<Utc>,
        duration: TimeDelta,
    ) -> anyhow::Result<()> {
        if changed {
            debug!(
                "Reporting as changed to idle for {} seconds since {}",
                duration.num_seconds(),
                last_input_time.format("%Y-%m-%d %H:%M:%S"),
            );
            self.ping(false, last_input_time, TimeDelta::zero()).await?;

            // ping with timestamp+1ms with the next event (to ensure the latest event gets retrieved by get_event)
            self.ping(true, last_input_time, duration + TimeDelta::milliseconds(1))
                .await
        } else {
            trace!(
                "Reporting as idle for {} seconds since {}",
                duration.num_seconds(),
                last_input_time.format("%Y-%m-%d %H:%M:%S"),
            );
            self.ping(true, last_input_time, duration).await
        }
    }

    async fn non_idle(&self, changed: bool, last_input_time: DateTime<Utc>) -> anyhow::Result<()> {
        if changed {
            debug!(
                "Reporting as no longer idle at {}",
                last_input_time.format("%Y-%m-%d %H:%M:%S")
            );

            self.ping(
                true,
                last_input_time - TimeDelta::milliseconds(1),
                TimeDelta::zero(),
            )
            .await?;

            self.ping(false, last_input_time, TimeDelta::zero()).await
        } else {
            trace!(
                "Reporting as not idle at {}",
                last_input_time.format("%Y-%m-%d %H:%M:%S")
            );
            self.ping(false, last_input_time, TimeDelta::zero()).await
        }
    }
}

fn queue_path(host: &str, port: u16) -> anyhow::Result<PathBuf> {
    let path =
        default_queue_path("awatcher", false).context("No heartbeat queue data directory")?;
    Ok(path
        .with_file_name("awatcher")
        .join(host)
        .join(port.to_string())
        .join(path.file_name().unwrap()))
}
