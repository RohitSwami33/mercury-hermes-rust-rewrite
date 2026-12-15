use super::*;

impl Shared {
    /// The private profile client can hand a scheduled wakeup to an adapter.
    /// Neither action accepts a draft, changes the schedule or runs a prompt inline.
    pub(super) async fn external_routine(self: &Arc<Self>, params: &Value, arm: bool) -> RpcResult {
        if required_string(params, "profile_id")? != self.profile_id {
            return Err(RpcError::invalid("Use the routine's owning profile"));
        }
        let job_id = required_string(params, "job_id")?.to_owned();
        let fire = if arm {
            None
        } else {
            Some(cron::ExternalFire {
                profile_id: self.profile_id.clone(),
                job_id: job_id.clone(),
                fire_at: required_string(params, "fire_at")?.to_owned(),
                token: required_string(params, "token")?.to_owned(),
            })
        };
        let shared = self.clone();
        let result = tokio::task::spawn_blocking(move || -> RpcResult {
            let _guard = lock(&shared.admissions);
            shared.require_admission()?;
            let now = chrono::Utc::now();
            match fire {
                None => {
                    let ticket = shared
                        .scheduler
                        .arm_external(&shared.profile_id, &job_id, now)
                        .map_err(|err| RpcError::invalid(err.to_string()))?;
                    Ok(json!(ticket))
                }
                Some(fire) => {
                    let ready = shared.provider().validate().is_ok();
                    let receipt = shared
                        .scheduler
                        .fire_external(&fire, now, ready)
                        .map_err(|err| RpcError::invalid(err.to_string()))?;
                    Ok(json!({
                        "status": if receipt.duplicate { "duplicate" } else { "accepted" },
                        "job_id": job_id,
                        "run_id": receipt.run_id,
                    }))
                }
            }
        })
        .await
        .map_err(RpcError::internal)??;
        if result["status"] == "accepted" {
            self.scheduler_notify.notify_one();
        }
        Ok(result)
    }
}
