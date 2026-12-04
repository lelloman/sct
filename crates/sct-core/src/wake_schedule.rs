//! The storage wake schedule. ScT only records it; the storage gateway in front
//! of ScT enforces it, because only the gateway runs while the storage sleeps.
use crate::{
    auth::{self, Actor},
    error::{Result, id},
    lease::Writer,
    management::audit,
    roots::revision,
};
use sct_protocol::*;
use sqlx::{PgConnection, Row};

async fn read(db: &mut PgConnection, lock: bool) -> Result<(sqlx::postgres::PgRow, WakeSchedule)> {
    // Absent until first use (and after recovery of a catalog that never had one).
    sqlx::query("INSERT INTO wake_schedule(revision) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(id())
        .execute(&mut *db)
        .await?;
    let row = sqlx::query(if lock {
        "SELECT * FROM wake_schedule FOR UPDATE"
    } else {
        "SELECT * FROM wake_schedule"
    })
    .fetch_one(db)
    .await?;
    let start: Option<i32> = row.get("start_minute_utc");
    let duration: Option<i32> = row.get("duration_minutes");
    let window = match (start, duration) {
        (Some(start), Some(duration)) => Some(WakeWindow {
            start_minute_utc: (start as u64).try_into()?,
            duration_minutes: (duration as u64).try_into()?,
        }),
        _ => None,
    };
    let schedule = WakeSchedule {
        revision: row.get::<String, _>("revision").parse()?,
        window,
    };
    Ok((row, schedule))
}

impl Writer {
    /// Any authenticated principal may read the schedule: the storage gateway
    /// reads it with a credential that has no grants.
    pub async fn wake_schedule(&self, actor: &Actor) -> Result<WakeSchedule> {
        let mut tx = self.transaction().await?;
        auth::administrator(&mut tx, actor).await?;
        let (_, schedule) = read(&mut tx, false).await?;
        tx.commit().await?;
        Ok(schedule)
    }

    pub async fn update_wake_schedule(
        &self,
        actor: &Actor,
        request: &UpdateWakeScheduleRequest,
    ) -> Result<WakeSchedule> {
        let mut tx = self.transaction().await?;
        auth::admin(&mut tx, actor).await?;
        let (row, _) = read(&mut tx, true).await?;
        revision(&row, &request.expected_revision)?;
        let rev = id();
        sqlx::query("UPDATE wake_schedule SET revision=$1,start_minute_utc=$2,duration_minutes=$3")
            .bind(&rev)
            .bind(
                request
                    .window
                    .as_ref()
                    .map(|w| w.start_minute_utc.get() as i32),
            )
            .bind(
                request
                    .window
                    .as_ref()
                    .map(|w| w.duration_minutes.get() as i32),
            )
            .execute(&mut *tx)
            .await?;
        audit(
            &mut tx,
            actor,
            None,
            "wake_schedule.updated",
            serde_json::json!({"window": request.window}),
        )
        .await?;
        let (_, schedule) = read(&mut tx, false).await?;
        tx.commit().await?;
        Ok(schedule)
    }
}
