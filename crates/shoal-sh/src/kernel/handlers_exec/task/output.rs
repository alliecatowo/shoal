//! Wiring from a task worker's command output to its live buffer and events.

use super::*;
use crate::kernel::state::Announce;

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
        let publish = Arc::new(move || {
            kernel.events.publish(
                &owner,
                &channel,
                json!({"$":"record","v":{"state":{"$":"str","v":"output"}}}),
            );
        });
        Arc::new(move |chunk: &[u8]| match output.push(chunk) {
            Announce::Nothing => {}
            Announce::Now => publish(),
            // The drain thread must not wait. At most one of these exists per
            // task, and it ends within the longest gap.
            Announce::After(mut delay) => {
                let (output, publish) = (output.clone(), publish.clone());
                let trailing = std::thread::Builder::new()
                    .name("shoal-task-output".into())
                    .spawn(move || {
                        loop {
                            std::thread::sleep(delay);
                            match output.flush() {
                                Announce::After(next) => delay = next,
                                Announce::Now => return publish(),
                                Announce::Nothing => return,
                            }
                        }
                    });
                // Without a thread the next chunk or completion still reports.
                drop(trailing);
            }
        })
    }
}
