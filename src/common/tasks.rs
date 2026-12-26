use std::time::Duration;

use nautilus_live::task::{TaskGroup, TaskRef};

use crate::websocket::client::KiteWsClientError;

const CLIENT_TASK_GRACEFUL_TIMEOUT: Duration = Duration::from_secs(2);
const CLIENT_TASK_ABORT_TIMEOUT: Duration = Duration::from_secs(2);

/// Separate session and command task groups so transport teardown keeps
/// session streams distinct from in-flight requests and order commands.
pub(crate) struct ClientTasks {
    pub(crate) session: TaskGroup,
    pub(crate) command: TaskGroup,
}

impl ClientTasks {
    pub(crate) fn new() -> Self {
        Self {
            session: TaskGroup::new(),
            command: TaskGroup::new(),
        }
    }

    pub(crate) fn begin_shutdown(&self) {
        self.session.begin_shutdown();
        self.command.begin_shutdown();
    }

    pub(crate) async fn prepare(&self) -> anyhow::Result<()> {
        let session_result = prepare_tasks(&self.session).await;
        let command_result = prepare_tasks(&self.command).await;
        combine_results(session_result, command_result, "command tasks")
    }

    pub(crate) async fn finish_shutdown(&self) -> anyhow::Result<()> {
        let session_result = finish_tasks(&self.session).await;
        let command_result = finish_tasks(&self.command).await;
        combine_results(session_result, command_result, "command tasks")
    }
}

pub(crate) fn ws_stream_is_running(task: Option<&TaskRef>) -> bool {
    task.is_some_and(TaskRef::is_active)
}

pub(crate) fn combine_disconnect_results(
    close_result: Result<(), KiteWsClientError>,
    tasks_result: anyhow::Result<()>,
) -> anyhow::Result<()> {
    combine_results(
        tasks_result,
        close_result.map_err(Into::into),
        "Kite WebSocket close",
    )
}

async fn finish_tasks(tasks: &TaskGroup) -> anyhow::Result<()> {
    tasks
        .finish_shutdown(CLIENT_TASK_GRACEFUL_TIMEOUT, CLIENT_TASK_ABORT_TIMEOUT)
        .await?;
    Ok(())
}

async fn prepare_tasks(tasks: &TaskGroup) -> anyhow::Result<()> {
    if !tasks.is_open() {
        tasks.begin_shutdown();
        finish_tasks(tasks).await?;
        tasks.start_generation()?;
    }
    Ok(())
}

fn combine_results(
    primary: anyhow::Result<()>,
    secondary: anyhow::Result<()>,
    secondary_label: &str,
) -> anyhow::Result<()> {
    match (primary, secondary) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(primary_error), Ok(())) => Err(primary_error),
        (Ok(()), Err(secondary_error)) => Err(secondary_error),
        (Err(primary_error), Err(secondary_error)) => {
            Err(primary_error.context(format!("{secondary_label} also failed: {secondary_error}")))
        }
    }
}
