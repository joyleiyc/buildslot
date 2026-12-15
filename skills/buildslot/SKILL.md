---
name: buildslot
description: Queue local builds, test suites, package installs and other memory-heavy commands across coding agents that share a host. Use to estimate a job, wait for its result, handle disk pressure, or cancel an owned ticket.
---

# Buildslot

Use one local queue across repositories. Run commands in the assigned checkout. The user installs the CLI and service once. If `buildslot` is missing from `PATH`, check `$HOME/.local/bin/buildslot`. If the service is unavailable, report the error and keep the task pending. Do not silently bypass it.

## Submit once

1. Choose a non-secret unique owner ID for this task. Keep it stable across shell invocations. Siblings need distinct IDs. Use the same ID for cancellation. If a native adapter already queues your command, use that adapter alone and follow its wake messages.
2. Run one foreground build per slot, preserving the command's argument boundaries. Put heavy work under the wrapper, including work launched by custom scripts. Reads, small edits and remote CI queries can run directly.

```sh
BUILDSLOT_OWNER=feature-a buildslot run -- cargo test --workspace
BUILDSLOT_OWNER=feature-b buildslot run --mib 4096 -- npm run build
```

3. Choose `--mib` for expensive compiles, full rebuilds or large integration suites when you know the expected peak. Include child workers. Check `buildslot config` for local budgets. Automatic estimates use the command class and recent successful peak RSS. Never lower an estimate simply to jump the queue.
4. Allow time for queueing and execution. Prefer your tool's tracked background job and wait facility when the shell has a short deadline. Keep the same owner and the same job. The default CLI invocation waits until admitted, runs the program once, and returns its exit status. Never start a duplicate because of a progress notification or a quiet interval.

## While waiting

- `Pending` means the ticket is queued. Read progress from stderr or `buildslot status`. Use native job notifications to wait. Release any unrelated publish lock while waiting.
- `Running` means the owner's supervisor started the child. `Ready` reports its exit code. Verify the actual test output before declaring success. A queue timeout does not count as a test result.
- On disk pressure, release only disposable, idle outputs created by this task. Keep source, user changes, shared caches, logs, handoff evidence, working trees and unrelated processes intact. Never put deliverables under `BUILDSLOT_TMP` or `TMPDIR`. These directories are removed at exit.
- Respect `BUILDSLOT_THREADS` when available. Keep the work in the foreground. Do not start detached jobs or several builds inside one slot.

## Cancel or recover

Use the full ticket ID from stderr or `buildslot status`. For example, with `ticket` set to that ID, run `BUILDSLOT_OWNER=feature-a buildslot cancel "$ticket"`. A `cancelling` receipt means the supervisor still needs to stop the group. Wait for the original job to terminate. On communication loss, reconcile the ticket, original process and output before proceeding.

Reserve `off`, `on`, global config changes and service administration for the operator. Never turn off admission to get a job through. Each agent remains responsible for its own commands, checks and results.
