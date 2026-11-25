//! Shared rules for floor plans and shelving unit positions.
//!
//! A shelving unit has at most one position, and it is always on the floor plan
//! its room is linked to. Whenever that link changes (the unit moves rooms, the
//! room is relinked, or either is deleted) the position is cleared, so a stored
//! position can never point at the wrong floor plan.

//!
//! It also runs AI placement suggestions. Those can take longer than API
//! Gateway's 30 second limit, so a request only records a job and hands it off:
//! on Lambda to a separate worker function with a longer timeout, locally to a
//! Tokio task. The browser polls the job until it finishes.

use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

use crate::models::{FloorPlanRoom, FloorPlanUnit, PlacementSuggestion, UnitPosition};
use crate::services::s3::S3Service;
use crate::services::VisionService;

/// Largest floor plan image accepted. The AI placement request sends the image
/// base64-encoded, and the Anthropic API allows 10 MB per encoded image.
pub const MAX_FLOOR_PLAN_BYTES: i64 = 7 * 1024 * 1024;

/// Largest width or height accepted, matching the Anthropic API image limit.
pub const MAX_FLOOR_PLAN_DIMENSION: i32 = 8000;

/// File extension for an allowed floor plan content type.
pub fn floor_plan_extension(content_type: &str) -> Option<&'static str> {
    match content_type {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

/// Build the storage key for a new floor plan upload.
pub fn new_floor_plan_key(extension: &str) -> String {
    format!("floor-plans/{}.{}", Uuid::new_v4(), extension)
}

/// Check that a key was produced by [`new_floor_plan_key`] for this content
/// type, so clients cannot register (and later delete) arbitrary objects.
pub fn is_floor_plan_key(s3_key: &str, content_type: &str) -> bool {
    let Some(extension) = floor_plan_extension(content_type) else {
        return false;
    };
    s3_key
        .strip_prefix("floor-plans/")
        .and_then(|rest| rest.strip_suffix(extension))
        .and_then(|rest| rest.strip_suffix('.'))
        .is_some_and(|id| Uuid::parse_str(id).is_ok())
}

/// A position coordinate must be a real number between 0 and 100.
pub fn is_valid_percent(value: f64) -> bool {
    value.is_finite() && (0.0..=100.0).contains(&value)
}

/// Remove a shelving unit's position. Failures are logged, not returned, so
/// they never block the delete or move that triggered the cleanup.
pub async fn clear_unit_position(db: &PgPool, shelving_unit_id: Uuid) {
    if let Err(e) = sqlx::query("DELETE FROM shelving_unit_positions WHERE shelving_unit_id = $1")
        .bind(shelving_unit_id)
        .execute(db)
        .await
    {
        tracing::warn!(
            "Failed to clear floor plan position for unit {}: {:?}",
            shelving_unit_id,
            e
        );
    }
}

/// Remove the positions of every shelving unit in a room.
pub async fn clear_room_positions(db: &PgPool, room_id: Uuid) {
    if let Err(e) = sqlx::query(
        r#"
        DELETE FROM shelving_unit_positions
        WHERE shelving_unit_id IN (SELECT id FROM shelving_units WHERE room_id = $1)
        "#,
    )
    .bind(room_id)
    .execute(db)
    .await
    {
        tracing::warn!(
            "Failed to clear floor plan positions for room {}: {:?}",
            room_id,
            e
        );
    }
}

/// Rooms linked to a floor plan, each with its shelving units and positions.
pub async fn load_floor_plan_rooms(
    db: &PgPool,
    floor_plan_id: Uuid,
) -> Result<Vec<FloorPlanRoom>, sqlx::Error> {
    #[derive(sqlx::FromRow)]
    struct Row {
        room_id: Uuid,
        room_name: String,
        unit_id: Option<Uuid>,
        unit_name: Option<String>,
        unit_description: Option<String>,
        x_percent: Option<f64>,
        y_percent: Option<f64>,
    }

    let rows: Vec<Row> = sqlx::query_as(
        r#"
        SELECT
            r.id AS room_id,
            r.name AS room_name,
            su.id AS unit_id,
            su.name AS unit_name,
            su.description AS unit_description,
            p.x_percent,
            p.y_percent
        FROM rooms r
        LEFT JOIN shelving_units su ON su.room_id = r.id
        LEFT JOIN shelving_unit_positions p ON p.shelving_unit_id = su.id
        WHERE r.floor_plan_id = $1
        ORDER BY r.name, r.id, su.name, su.id
        "#,
    )
    .bind(floor_plan_id)
    .fetch_all(db)
    .await?;

    let mut rooms: Vec<FloorPlanRoom> = Vec::new();
    for row in rows {
        if rooms.last().map(|room| room.id) != Some(row.room_id) {
            rooms.push(FloorPlanRoom {
                id: row.room_id,
                name: row.room_name,
                units: Vec::new(),
            });
        }

        // A room with no shelving units still appears, with an empty list
        if let (Some(id), Some(name), Some(room)) = (row.unit_id, row.unit_name, rooms.last_mut()) {
            let position = match (row.x_percent, row.y_percent) {
                (Some(x_percent), Some(y_percent)) => Some(UnitPosition {
                    x_percent,
                    y_percent,
                }),
                _ => None,
            };
            room.units.push(FloorPlanUnit {
                id,
                name,
                description: row.unit_description,
                position,
            });
        }
    }

    Ok(rooms)
}

// ============================================================================
// Placement suggestion jobs
// ============================================================================

pub const JOB_PENDING: &str = "pending";
pub const JOB_RUNNING: &str = "running";
pub const JOB_COMPLETE: &str = "complete";
pub const JOB_FAILED: &str = "failed";

/// A job still pending or running after this long is reported as failed. It
/// is longer than the worker function's timeout, so a live job never trips it.
pub const JOB_STALE_AFTER_SECS: i64 = 600;

/// Message shown when a job never finished (the worker crashed or timed out).
pub const JOB_STALE_MESSAGE: &str = "The AI suggestion job did not finish. Please try again.";

/// `WORKER_MODE` value that makes the binary run as the suggestion worker.
pub const WORKER_MODE: &str = "floor_plan_suggestions";

/// Environment variable naming the worker function, set on the API function.
/// Unset locally, where jobs run in-process.
pub const WORKER_FUNCTION_ENV: &str = "FLOOR_PLAN_WORKER_FUNCTION";

/// Payload the API function sends to the worker function.
#[derive(Debug, Serialize, Deserialize)]
pub struct SuggestionJobEvent {
    pub job_id: Uuid,
}

/// What a job needs to run.
#[derive(Clone)]
pub struct SuggestionJobContext {
    pub db: PgPool,
    pub s3: Arc<S3Service>,
    pub vision: Arc<VisionService>,
}

/// Hands a recorded job to whatever will run it.
pub enum SuggestionJobDispatcher {
    /// Run on a Tokio task in this process (local development).
    Local,
    /// Invoke the worker Lambda asynchronously.
    Lambda {
        client: aws_sdk_lambda::Client,
        function_name: String,
    },
}

impl SuggestionJobDispatcher {
    pub async fn from_env() -> Self {
        match std::env::var(WORKER_FUNCTION_ENV) {
            Ok(function_name) if !function_name.is_empty() => {
                let config = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
                tracing::info!("Floor plan suggestions run in worker {}", function_name);
                Self::Lambda {
                    client: aws_sdk_lambda::Client::new(&config),
                    function_name,
                }
            }
            _ => Self::Local,
        }
    }

    pub async fn dispatch(
        &self,
        context: SuggestionJobContext,
        job_id: Uuid,
    ) -> anyhow::Result<()> {
        match self {
            Self::Local => {
                tokio::spawn(async move { run_suggestion_job(&context, job_id).await });
                Ok(())
            }
            Self::Lambda {
                client,
                function_name,
            } => {
                let payload = serde_json::to_vec(&SuggestionJobEvent { job_id })?;
                client
                    .invoke()
                    .function_name(function_name)
                    .invocation_type(aws_sdk_lambda::types::InvocationType::Event)
                    .payload(aws_sdk_lambda::primitives::Blob::new(payload))
                    .send()
                    .await?;
                Ok(())
            }
        }
    }
}

/// Run one suggestion job and record its outcome. Never returns an error: any
/// failure is written to the job so the browser can show it.
pub async fn run_suggestion_job(context: &SuggestionJobContext, job_id: Uuid) {
    // Claim the job, so a duplicate or retried invocation does nothing
    let claimed: Result<Option<(Uuid,)>, sqlx::Error> = sqlx::query_as(
        "UPDATE floor_plan_suggestion_jobs SET status = $2, updated_at = NOW() \
         WHERE id = $1 AND status = $3 RETURNING floor_plan_id",
    )
    .bind(job_id)
    .bind(JOB_RUNNING)
    .bind(JOB_PENDING)
    .fetch_optional(&context.db)
    .await;

    let floor_plan_id = match claimed {
        Ok(Some((floor_plan_id,))) => floor_plan_id,
        Ok(None) => {
            tracing::info!("Suggestion job {} already claimed or missing", job_id);
            return;
        }
        Err(e) => {
            tracing::error!("Failed to claim suggestion job {}: {:?}", job_id, e);
            return;
        }
    };

    let started = std::time::Instant::now();
    let outcome = suggest_placements(context, floor_plan_id).await;
    tracing::info!(
        "Suggestion job {} finished in {:.1}s ({})",
        job_id,
        started.elapsed().as_secs_f64(),
        if outcome.is_ok() { "ok" } else { "failed" }
    );

    let result = match outcome {
        Ok(suggestions) => {
            let suggestions = serde_json::to_string(&suggestions).unwrap_or_else(|_| "[]".into());
            sqlx::query(
                "UPDATE floor_plan_suggestion_jobs \
                 SET status = $2, suggestions = $3, updated_at = NOW() WHERE id = $1",
            )
            .bind(job_id)
            .bind(JOB_COMPLETE)
            .bind(suggestions)
            .execute(&context.db)
            .await
        }
        Err(message) => {
            sqlx::query(
                "UPDATE floor_plan_suggestion_jobs \
                 SET status = $2, error = $3, updated_at = NOW() WHERE id = $1",
            )
            .bind(job_id)
            .bind(JOB_FAILED)
            .bind(message)
            .execute(&context.db)
            .await
        }
    };

    if let Err(e) = result {
        tracing::error!("Failed to record suggestion job {}: {:?}", job_id, e);
    }
}

/// Ask the vision service where a floor plan's unplaced units belong. Errors
/// are worded for the user; details go to the log.
async fn suggest_placements(
    context: &SuggestionJobContext,
    floor_plan_id: Uuid,
) -> Result<Vec<PlacementSuggestion>, String> {
    let floor_plan: Option<(String, String)> =
        sqlx::query_as("SELECT s3_key, content_type FROM floor_plans WHERE id = $1")
            .bind(floor_plan_id)
            .fetch_optional(&context.db)
            .await
            .map_err(|e| {
                tracing::error!("Failed to fetch floor plan {}: {:?}", floor_plan_id, e);
                "Could not load this floor plan.".to_string()
            })?;
    let (s3_key, content_type) =
        floor_plan.ok_or_else(|| "This floor plan no longer exists.".to_string())?;

    let rooms = load_floor_plan_rooms(&context.db, floor_plan_id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to fetch floor plan rooms: {:?}", e);
            "Could not load the rooms on this floor plan.".to_string()
        })?;

    let has_unplaced_units = rooms
        .iter()
        .flat_map(|room| room.units.iter())
        .any(|unit| unit.position.is_none());
    if !has_unplaced_units {
        return Ok(vec![]);
    }

    let image = context.s3.get_object_bytes(&s3_key).await.map_err(|e| {
        tracing::error!("Failed to download floor plan image: {:?}", e);
        "Could not read the floor plan image.".to_string()
    })?;

    context
        .vision
        .suggest_floor_plan_placements(&image, &content_type, &rooms)
        .await
        .map_err(|e| {
            tracing::error!("Failed to get placement suggestions: {:?}", e);
            e.to_string()
        })
}

/// Entry point when the binary runs as the suggestion worker Lambda.
pub async fn run_suggestion_worker(db: PgPool) -> anyhow::Result<()> {
    let s3 = S3Service::new()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to initialize S3 service: {:?}", e))?;
    let vision = VisionService::new()?;
    let context = SuggestionJobContext {
        db,
        s3: Arc::new(s3),
        vision: Arc::new(vision),
    };

    lambda_runtime::run(lambda_runtime::service_fn(
        move |event: lambda_runtime::LambdaEvent<SuggestionJobEvent>| {
            let context = context.clone();
            async move {
                run_suggestion_job(&context, event.payload.job_id).await;
                Ok::<(), lambda_runtime::Error>(())
            }
        },
    ))
    .await
    .map_err(|e| anyhow::anyhow!("Lambda runtime error: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_floor_plan_extension_allowlist() {
        assert_eq!(floor_plan_extension("image/png"), Some("png"));
        assert_eq!(floor_plan_extension("image/jpeg"), Some("jpg"));
        assert_eq!(floor_plan_extension("image/webp"), Some("webp"));
        assert_eq!(floor_plan_extension("image/heic"), None);
        assert_eq!(floor_plan_extension("application/pdf"), None);
    }

    #[test]
    fn test_generated_keys_are_accepted() {
        let key = new_floor_plan_key("png");
        assert!(is_floor_plan_key(&key, "image/png"));
    }

    #[test]
    fn test_foreign_keys_are_rejected() {
        let id = Uuid::new_v4();
        // Another entity's object
        assert!(!is_floor_plan_key(
            &format!("room/{}/{}.png", id, id),
            "image/png"
        ));
        // Extension does not match the content type
        assert!(!is_floor_plan_key(
            &format!("floor-plans/{}.png", id),
            "image/jpeg"
        ));
        // Not a generated id
        assert!(!is_floor_plan_key("floor-plans/../secret.png", "image/png"));
        assert!(!is_floor_plan_key("floor-plans/.png", "image/png"));
        // Unsupported type
        assert!(!is_floor_plan_key(
            &format!("floor-plans/{}.gif", id),
            "image/gif"
        ));
    }

    #[test]
    fn test_is_valid_percent() {
        assert!(is_valid_percent(0.0));
        assert!(is_valid_percent(42.5));
        assert!(is_valid_percent(100.0));
        assert!(!is_valid_percent(-0.1));
        assert!(!is_valid_percent(100.1));
        assert!(!is_valid_percent(f64::NAN));
        assert!(!is_valid_percent(f64::INFINITY));
    }
}
