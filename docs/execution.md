# Execution and resource use

One native process schedules jobs. The UI is a separate, optional native HTTP server that serves a small embedded HTML/JavaScript page. No JavaScript runtime is installed with Vardr. Closing the browser or UI server does not affect `serve`.

The scheduler sleeps between two-second checks. Default scheduled concurrency is one, including failure investigations; increase `max_concurrency` deliberately. [Continuous jobs](jobs.md#continuous-jobs) and their investigations run outside that limit: each one is a single supervised process that wakes for output or every quarter second. Manual CLI/UI runs are explicit and can run other jobs concurrently, but every job has an OS file lock that prevents overlap across all entry points.

Output streams into a per-run file with a default 1 MiB cap. Remaining output is drained and discarded so a verbose child cannot deadlock on a full pipe. A continuous process instead keeps its newest output, at most two caps per run. Vardr retains 30 completed runs per job by default. Records and investigation output are separate. Logs can contain sensitive command output; the data root is private to the current user on Unix.

## Schedules

- Interval minimum is 10 seconds. Intervals are anchored at registration/edit time and advance by whole intervals.
- Daily schedules use the specified timezone. During a fall-back repeated hour, run once at the earlier occurrence. A nonexistent spring-forward time is skipped.
- `catch_up: false`: occurrences more than 60 seconds late are skipped. A busy machine or concurrency limit can make a job late.
- `catch_up: true`: after an interruption, coalesce missed occurrences into the latest one. Never replay a whole backlog.
- New and edited definitions establish a fresh scheduling baseline, except that `apply` and `rollback` preserve it when switching releases. Pausing/resuming does not replay the time spent paused.
- Jobs compete by due time, oldest first. A manual run does not move the scheduled watermark.
- Continuous jobs have no occurrences. Their run window's `until` is a wall-clock deadline stored in the definition, so restarts cannot reset it.

`vardr status` lists `overdue` jobs: enabled jobs with an occurrence that has waited more than 60 seconds to start, as `{"id", "due_at"}`. `due_at` is the latest such occurrence. `unchecked` names jobs whose definition or schedule state could not be read. Both are worked out from the definitions and schedule state when you run it, so they also work while the scheduler is stopped or stuck.

- A job waiting for a free `max_concurrency` slot is listed. A job whose previous scheduled run is still going is not.
- A manual run does not claim the scheduled occurrence. The job stays listed until the scheduler handles that occurrence. If the manual run is still going, the occurrence is skipped. `history` records that, unless the scheduler drops it as a late `catch_up: false` occurrence.
- An occurrence stops being overdue once the scheduler claims it, even if the run then fails. A target that could not start is a failed run in `history`; an error before the run could be recorded is in `service.errors`.
- Which scheduled runs are going comes from the scheduler's last report. A scheduler that hangs can hide those jobs for about 90 seconds, until `service_warning` marks the report stale.
- An empty `overdue` does not mean that runs succeeded, that continuous jobs are running, or that nothing was skipped: a running scheduler skips a late `catch_up: false` occurrence, which is then no longer overdue.

This is **at-most-once dispatch**, not exactly-once external effects. Dispatch intent is persisted before spawning. A crash between these steps can miss an invocation; a crash during a command can leave partial side effects. On scheduler restart, abandoned running records become `interrupted`; Vardr does not automatically retry them. Inspect effects before retrying a job that sends messages, purchases, or changes external systems.

## Lifetimes

The runner uses nonblocking pipes and creates a process group per local command. Escaped descendants cannot keep pipe handling alive beyond the 250 ms cleanup grace. On timeout or normal SIGINT/SIGTERM shutdown, the group is killed and the child reaped. A continuous job's process group gets SIGTERM and 10 seconds to exit before SIGKILL, which fits within launchd's 20-second limit for stopping the scheduler. Commands that are not continuous should finish their work within their process lifetime; they should not leave daemons behind. A machine power loss or SIGKILL can bypass cleanup. The next scheduler startup marks unfinished records for inspection, but does not claim that every escaped child or external operation stopped. A continuous job's process can survive such a crash: its process group is recorded by PID and kernel start time, so the next scheduler stops it (SIGTERM, then SIGKILL after 10 seconds) before starting a new one, and never signals a reused PID. Until then its output is lost: its output pipe closed with the scheduler, so writing output raises SIGPIPE, which ends a process that does not ignore it. A descendant that moved itself out of that process group (for example a daemon that called `setsid`) escapes this, as it escapes a normal stop.

Malformed job files are reported individually and do not block valid jobs. Corrupt history for one job is exposed as a recovery/history error. Startup failures that can still write the data directory leave a bounded last-error record in `service.json`.

T3 dispatch uses bounded HTTP requests. The agent continues under T3's lifetime and approval controls, not Vardr's local process timeout. Its receipt is recorded as `dispatched`; job `timeout_seconds` currently applies to command/CLI execution, not the remote T3 task.

## Existing schedulers

`discover` reads `launchctl list` for the current user. It changes nothing. Existing LaunchAgents, Codex schedules, and T3 schedules stay independent. Adoption and combined inventory are not implemented in this draft.

## Current limits

One user and one host per installation, local filesystem storage, no distributed lock. The dashboard binds only to `127.0.0.1`, rejects unexpected Host headers, and requires a private entry URL (or its strict HttpOnly cookie) for the page and a per-process API token for requests. It is not a remote control server. Multi-machine viewing needs a deliberate authenticated transport in a future version.

Jobs execute as the current user, not inside a Vardr sandbox. Store definitions only from trusted sources. No private machine configuration belongs in this public repository.
