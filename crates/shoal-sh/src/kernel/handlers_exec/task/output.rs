//! Wiring from a task worker's command output to its live buffer and events.

use super::*;

impl Kernel {
    /// Feed a task's live output buffer, announcing on its event channel that
    /// there is something new to read.
    pub(super) fn task_output_tap(
        self: &Arc<Self>,
        task: &Arc<TaskEntry>,
        task_id: String,
    ) -> crate::exec::OutputTap {
        let kernel = self.clone();
        let output = task.output.clone();
        let owner = task.owner.clone();
        let channel = format!("task.{task_id}");
        Arc::new(move |chunk: &[u8]| {
            if output.push(chunk) {
                kernel.events.publish(
                    &owner,
                    &channel,
                    json!({"$":"record","v":{"state":{"$":"str","v":"output"}}}),
                );
            }
        })
    }
}
