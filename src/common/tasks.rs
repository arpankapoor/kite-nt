use std::time::Duration;

use nautilus_live::task::{TaskGroup, TaskRef};

use crate::websocket::client::KiteWsClientError;

const CLIENT_TASK_GRACEFUL_TIMEOUT: Duration = Duration::from_secs(2);
const CLIENT_TASK_ABORT_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) fn ws_stream_is_running(task: Option<&TaskRef>) -> bool {
    task.is_some_and(TaskRef::is_active)
}

pub(crate) async fn finish_tasks(tasks: &TaskGroup) -> anyhow::Result<()> {
    tasks
        .finish_shutdown(CLIENT_TASK_GRACEFUL_TIMEOUT, CLIENT_TASK_ABORT_TIMEOUT)
        .await?;
    Ok(())
}

pub(crate) async fn prepare_tasks(tasks: &TaskGroup) -> anyhow::Result<()> {
    if !tasks.is_open() {
        tasks.begin_shutdown();
        finish_tasks(tasks).await?;
        tasks.start_generation()?;
    }
    Ok(())
}

pub(crate) fn combine_disconnect_results(
    close_result: Result<(), KiteWsClientError>,
    tasks_result: anyhow::Result<()>,
) -> anyhow::Result<()> {
    match (close_result, tasks_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error.into()),
        (Ok(()), Err(error)) => Err(error),
        (Err(close_error), Err(tasks_error)) => {
            Err(tasks_error.context(format!("Kite WebSocket close also failed: {close_error}")))
        }
    }
}
