# Job definitions

`vardr put FILE.json` validates the whole definition before saving. `vardr show ID` returns the exact saved definition, including the revision required to update it. Unknown fields are rejected.

`vardr remove ID` deletes the definition with its schedule state and run history. It is refused while a run is in progress (a continuous job is first paused and removed once the scheduler has stopped its process; see below), and cannot be undone; use `pause` to stop a job while keeping its history. A job later created with the same ID continues the removed job's revision numbers, so an edit or scheduled run prepared for the removed job is rejected instead of applying to the new one.

Required fields:

- `id`: 1–64 lowercase ASCII letters, numbers, and hyphens. Stable file/CLI identity.
- `name`, `purpose`: nonempty human descriptions.
- `cwd`: an absolute working directory on this installation's machine. A temporarily missing directory produces a per-job run failure; it does not prevent other jobs from running.
- `target`: one of the targets below.
- `schedule`: `{"type":"manual"}`, `{"type":"interval","seconds":3600}`, or `{"type":"daily","time":"03:10","timezone":"Europe/Copenhagen","weekdays":[1,2,3,4,5]}`. Weekdays use Monday=1 to Sunday=7; omitted/empty means every day. `{"type":"continuous"}` or `{"type":"continuous","until":"2026-12-12T09:00:00Z"}` keeps a command running; see [continuous jobs](#continuous-jobs).

Optional fields: `project`, `machine`, `enabled` (default true), `catch_up` (default false), `timeout_seconds` (default 3600), `prompt` (required for agent targets), `investigation`. `catch_up` and `timeout_seconds` apply to one invocation of an interval, daily or manual job; continuous jobs ignore them. The tool maintains `revision` and `updated_at`.

`machine` is a display label. The local data directory determines execution ownership. Do not copy the same enabled schedules to two hosts unless you want two independent executions.

## Ordinary commands

`{"type":"command","argv":["/bin/echo","hello"]}`

Arguments are passed directly, without shell interpolation. An explicit `/bin/sh -c` command is supported if a shell is part of the intended task. The environment is inherited from Vardr. Do not put credentials in argv or public job examples.

## Deploying committed subtrees with apply

**Snapshot deployment is optional and opt-in per job.** By default, command jobs run directly in the working directory you configure (`Direct` mode), and existing job definitions continue working unchanged without migration. Note that in direct mode, any edit saved in that working directory takes effect on the next scheduled run.

To keep unfinished or uncommitted checkout edits out of scheduled and continuous runs without duplicating full repositories or virtual environments, deploy committed Git subtrees with `vardr apply`. Update the running Vardr scheduler to a version that supports `deployment` before applying your first job, because older schedulers reject unknown fields in job definitions.

For example, for a saved command `["/usr/bin/python3", "scripts/check.py"]` (or `["/usr/bin/python3", "-m", "my_pkg"]` with `--cwd-subdir`):

```sh
vardr apply check --repo /abs/path/to/repo --ref main --path scripts --dry-run
vardr apply check --repo /abs/path/to/repo --ref main --path scripts
```

`vardr apply` reads exact committed blobs directly from Git's object database (`git ls-tree -r -z` + `git cat-file --batch`) with `--no-optional-locks`, `--literal-pathspecs`, and inherited `GIT_*` overrides cleared. Uncommitted working-tree edits, untracked files, bytecode caches, and `.gitattributes` filters (`export-ignore`, `export-subst`, smudge/CRLF filters) are never applied. Symlinks, Git submodules, overlapping paths, missing paths, and traversal paths are rejected. Releases accept up to 4,096 regular files totaling 64 MiB.

Each release is staged atomically and locked read-only under `releases/ID/<release-id>/files/` in Vardr's private home, then activated by setting the job's `cwd` to that release (or `files/<cwd-subdir>` when `--cwd-subdir` is set) via a revision-checked save. As a best-effort guard against accidental live-checkout references, `vardr apply` rejects `argv` entries (standalone or embedded paths) and `PYTHONPATH` / `NODE_PATH` entries that point directly into the source checkout, and on first apply checks that existing relative `argv` paths (and `-m` top-level modules) still resolve inside the release `cwd`. Shell command strings cannot be parsed exhaustively, so always use release-relative paths in `argv` (pass `--cwd-subdir` for module execution such as `python3 -m pkg.cli`) and pass any mutable data directories separately via flags or environment variables.

After the first apply, Vardr remembers `repo`, `ref`, `paths`, `cwd_subdir`, and `original_cwd` on the job definition:

- `vardr apply check --dry-run` previews the commit, file list, byte total, and SHA-256 digest without writing to disk.
- `vardr apply check --expect DIGEST` pins the reviewed digest before activating.
- `vardr apply --project NAME` re-applies every already-deployed job in that project, reporting per-job outcomes even if one job fails.
- `vardr rollback check` switches immediately back to the retained previous release without touching the source Git repository, keeping the job's current `repo`/`ref` settings while restoring that release's `paths` and `cwd_subdir`. Rollback switches `cwd` and release metadata only; `argv` and `env` remain as currently configured on the job.
- To return a job to direct mode, save it via `vardr put` with `cwd` restored to your working directory (recorded in `deployment.original_cwd`) and `deployment` omitted. Saving a job whose `cwd` disagrees with its `deployment` — or whose `deployment` is cleared while `cwd` still points into `releases/` — is rejected.

### Retention and stale-commit checks

Vardr keeps the active release plus one previous release for rollback (`active + 1`) and automatically prunes older releases when the job is idle — after `apply`, after a finished one-shot run, and between restarts of a continuous job. Pruning renames old releases aside before releasing locks so due occurrences are never dropped and partial deletes cannot corrupt a release. Removing a job (`vardr remove`) deletes its retained releases.

Switching releases preserves the scheduling baseline so pending occurrences stay due and reserved dispatches are not dropped. Continuous jobs restart cleanly because their working directory changes.

`vardr status`, `vardr list` (text and `--json`), and the dashboard perform parallel, deduplicated, read-only path-scoped checks (`git rev-list -n 1 <ref> -- <paths...>`) to flag when committed changes in the deployed subtrees have not been applied yet (or when the ref has diverged). Unrelated commits elsewhere in the repository do not trigger false staleness, and Vardr never auto-applies commits.

## Continuous jobs

A continuous job keeps one process running while it is enabled, for watchers and similar long-lived commands:

```json
{
  "id": "network-watch",
  "name": "Network watcher",
  "purpose": "Record network events for later review.",
  "cwd": "/tmp",
  "target": { "type": "command", "argv": ["/usr/local/bin/example-watcher", "--verbose"] },
  "schedule": { "type": "continuous", "until": "2026-12-12T09:00:00Z" }
}
```

Omit `until` to run without an end. Only command targets can be continuous; agent and T3 targets run once per invocation.

- **Starting.** The running scheduler (`vardr serve`, or the installed service) starts the process within a few seconds of the job being saved or resumed, and when the scheduler itself starts. `serve --once` does not start continuous jobs. Continuous jobs do not count toward `max_concurrency`, so they never delay interval or daily jobs.
- **Exits.** A process that exits on its own, with any exit code, is restarted. While it keeps exiting within five minutes of starting, restarts back off 1, 2, 4 … seconds up to five minutes; a process that ran longer restarts after one second. After three such early exits in a row, `vardr status` and the dashboard report a crash loop until a process runs for five minutes.
- **Stopping.** Pausing, an edit to the command (`argv` or `env`) or working directory, a schedule that is no longer continuous, removal, a definition that becomes unreadable, the end of the run window and scheduler shutdown stop the process: SIGTERM to its process group, then SIGKILL after 10 seconds. The run is recorded as `stopped`, with the reason in its `error` field (`paused`, `definition changed`, `run window ended`, `scheduler stopped`, …). After such an edit a new process starts with the new definition.
- **Other edits.** A new run window or a changed `name`, `purpose`, `project`, `machine` or `investigation` applies to the running process without restarting it: a new `until` decides when the current process ends, and the current run keeps the revision it started with while later restarts and investigations use the edited definition.
- **Removing.** `vardr remove` (and the dashboard's Delete) pauses an enabled continuous job, waits up to 18 seconds for the scheduler to stop its process, then deletes it. If the process, or a failure investigation it started, has not finished by then, the job stays paused; run `remove` again.
- **Run window.** `until` is an absolute deadline. Pausing does not extend it, and scheduler or machine restarts do not reset it. After it passes, the job stays enabled but is not restarted. `vardr schedule ID --continuous --for 7d` sets a new window from now (`s`, `m`, `h` or `d`), `--until 2026-12-12T09:00:00+01:00` sets an exact end, and `--continuous` alone removes the end.
- **Runs and output.** Each process lifetime is one run in `history`, and `logs` shows the current process's output while it runs. A continuous process keeps its newest output: when its log reaches `log_limit_bytes` it replaces the run's previous log file, so each run keeps at most two limits of recent output, and `logs` notes that older output was discarded.
- **Manual runs.** `vardr run` and the dashboard's Run now are refused; resume the job instead.
- **Investigations.** A failed exit (nonzero, or a launch failure) can start the configured investigator, subject to its cooldown, while the process restarts. One investigation per job runs at a time: a failure while one is running is not investigated. A deliberately stopped process is never investigated. A running investigation keeps the job's run lock, so after a pause or edit the new process starts, and a removal completes, only once that investigation finishes (or times out); scheduler shutdown interrupts it. Once the scheduler has installed an automatic update, it starts no further investigations, waits for running ones, then restarts every continuous process under the new binary.
- **Crash recovery.** While a process runs, its job's state records its PID together with the kernel's start time for it (and, on Linux, the boot ID). If the scheduler is killed without cleanup (SIGKILL, a crash), the process keeps running; the next scheduler start, or `vardr remove` if no scheduler runs, stops it gracefully, as above, before anything starts a new one. A PID that now belongs to another process, or a record from before a reboot, is never signalled. The run it was in is recorded as `interrupted`.

## Codex and Claude Code

`{"type":"codex"}` or `{"type":"claude"}`. Both accept optional `model`. Without it, the installed CLI's configured default applies. Install and authenticate the CLI separately.

Prompts go through stdin, not process arguments. Codex uses `exec --sandbox read-only`; Claude uses print mode with plan permissions. These built-in targets are for inspection/research and diagnosis. To run a different explicitly chosen CLI permission/profile configuration, use an ordinary command target. Vardr does not add permission-bypass flags.

Codex working directories normally need to be trusted Git repositories. A supervisor's environment may differ from an interactive terminal. The macOS installer records the installing terminal's PATH, but never copies credentials into its plist. Reinstall the service if executable locations change.

## T3 Code

The target fields are:

- `type`: `t3`.
- `endpoint`: the actual Streamable HTTP MCP URL supplied by your T3 environment. HTTPS, or loopback HTTP only.
- Exactly one credential reference: `authorization_env` names an environment variable containing the full Authorization header, including its scheme; `authorization_gopass` names a one-line gopass entry containing that header. No token value is stored in the job definition.
- `project_id`: the actual T3 project ID.
- `model_selection`: optional selection object using the live T3 provider instance/model catalog. Omit to use the project's default.

Vardr initializes an MCP session, calls `t3_thread_launch` with the project root, prompt, and approval-required permissions, and saves the returned receipt. No worktree is created. It does not borrow a provider's CLI as a substitute for T3 orchestration. MCP JSON and SSE responses are supported, including negotiated session/protocol headers.

The T3 project determines the actual checkout. For cross-machine investigations, the prompt includes the last 16 KiB of the failed run's output, plus its result and purpose; paths refer to the execution host. The investigator may need additional authorized access to that host for deeper diagnosis.

**Credentials must remain valid outside the creating agent turn.** Session-scoped `T3_ACP_MCP_*` values are useful for immediate integration but are not a durable unattended setup. Use an endpoint and authorization provisioned by your T3 deployment. Vardr does not scrape T3's databases or token files. If your T3 environment cannot provide durable external access, keep T3 recurring work in T3's scheduler and use its native tools to call Vardr's CLI for local jobs.

**Installed macOS service:** use `authorization_gopass` for a secret-store entry that the logged-in user can read unattended. The installer preserves PATH, so gopass must be present there, and the normal GPG agent must be able to unlock the entry without a prompt. Resolution uses `gopass show -o`, captures at most 8 KiB in memory, discards stderr, and stops after ten seconds. No resolved secret is written to a log or plist. An unavailable/locked secret store produces a visible failed run. `authorization_env` is suitable when the supervisor already provisions that variable; an installed LaunchAgent does not inherit arbitrary variables from the installing shell. Vardr does not create credentials or change the secret store.

Dispatch is intentionally not retried: T3's thread-launch operation has no idempotency key. After an ambiguous launch response, the run is `dispatch_unknown`, no automatic investigator is launched, and you must inspect T3 before retrying. Vardr's run record does not claim remote completion.

## Failure investigation

`investigation` contains `enabled`, `target`, `cooldown_seconds` (default 3600), and `timeout_seconds` (default 600). Any target above can be used. Agent targets receive the investigation prompt as usual; a command target receives it on stdin. Only explicitly enabled investigations start an agent. The prompt requests a diagnosis and proposed fix, with no retries, edits, schedule changes, or messages.

One investigation is attempted per failed local run, subject to the per-job cooldown. Attempts are recorded before launch. The investigator has its own bounded output and result. Investigation failure never recursively launches another investigator, and investigation success never clears the original job's failure.

Investigations can transmit the included failure evidence to the configured provider or T3 environment. Enable them only for jobs whose output you want that target to inspect. The log is marked as untrusted evidence in the prompt. Built-in Codex/Claude modes constrain editing; a custom command or T3 tool access still operates within its own authorization system.
