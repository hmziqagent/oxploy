use oxploy_infra::db::entities::notification;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

use crate::error::NotificationError;
use crate::types::{NotificationEvent, NotificationMessage};

pub(crate) async fn restrict(
    db: &DatabaseConnection,
    event: NotificationEvent,
    message: &NotificationMessage,
    channels: &mut Vec<notification::Model>,
) -> Result<(), NotificationError> {
    if let Some(organizations) = &message.organization_ids {
        channels.retain(|channel| organizations.contains(&channel.organization_id));
    }
    if channels.iter().all(|channel| channel.project_ids.is_none()) {
        return Ok(());
    }
    let project = match (&message.project_id, &message.service_id) {
        (Some(project), _) => Some(project.clone()),
        (None, Some(service)) => project_of(db, service).await?,
        (None, None) => None,
    };
    let needs_project = event.is_project_event() || message.service_id.is_some();
    channels.retain(|channel| {
        let Some(chosen) = &channel.project_ids else { return true };
        match &project {
            Some(project) => chosen
                .as_array()
                .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(project))),
            None => !needs_project,
        }
    });
    Ok(())
}

async fn project_of(
    db: &DatabaseConnection,
    service_id: &str,
) -> Result<Option<String>, NotificationError> {
    let statement = Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        r#"SELECT e.project_id AS project_id FROM environment e JOIN (
            SELECT "environmentId" FROM application WHERE "applicationId" = $1 OR app_name = $1
            UNION ALL SELECT "environmentId" FROM compose WHERE "composeId" = $1 OR app_name = $1
            UNION ALL SELECT "environmentId" FROM postgres WHERE "postgresId" = $1 OR app_name = $1
            UNION ALL SELECT "environmentId" FROM mysql WHERE "mysqlId" = $1 OR app_name = $1
            UNION ALL SELECT "environmentId" FROM mariadb WHERE "mariadbId" = $1 OR app_name = $1
            UNION ALL SELECT "environmentId" FROM mongo WHERE "mongoId" = $1 OR app_name = $1
            UNION ALL SELECT "environmentId" FROM redis WHERE "redisId" = $1 OR app_name = $1
            UNION ALL SELECT "environmentId" FROM libsql WHERE "libsqlId" = $1 OR app_name = $1
            UNION ALL SELECT "environmentId" FROM engine_database
                WHERE "engineDatabaseId" = $1 OR app_name = $1
            UNION ALL SELECT c."environmentId" FROM compose_service_database d
                JOIN compose c ON c."composeId" = d."composeId" WHERE d."serviceDatabaseId" = $1
        ) s ON s."environmentId" = e."environmentId" LIMIT 1"#,
        [service_id.into()],
    );
    let row =
        db.query_one(statement).await.map_err(|e| NotificationError::database(e.to_string()))?;
    Ok(row.and_then(|row| row.try_get("", "project_id").ok()))
}
