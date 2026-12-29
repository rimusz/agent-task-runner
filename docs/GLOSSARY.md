# Glossary

Short names used in the docs. Each line says where to read more.

- **Hub.** The process that claims GitHub issues and hands each one to a worker. [Hub and workers](hub-and-workers.md).
- **Worker.** A machine that runs tasks. A host can be a worker only, or a hub and a worker. [Who serves what](hub-and-workers.md#who-serves-what).
- **Dashboard.** The read-only web page. On a hub, `/` is the hub dashboard. A worker's own small page is on that machine only. [Dashboard](CONFIG.md#dashboard).
- **Machine page.** This host's own dashboard (`/` when there is no hub, `/machine` on a hub). Filters and click-to-sort columns change only the view.
- **Roster page.** `/roster` on the dashboard, only with an assistant roster: a card per bot and the messages between them. [Roster page](CONFIG.md#roster-page).
- **Confirm.** A chat card with Confirm and Cancel. The command runs only after Confirm. A pending confirm lasts 10 minutes, then it is dropped. It is also dropped on restart. [Telegram](CONFIG.md#telegram).
- **Provider.** One coding CLI (Claude, Grok, Codex, and the others you configure). [Providers](HOW-IT-WORKS.md#providers).
- **Class label.** The label the hub copies onto the task, such as the coding or proof class. A task has one. The worker's `[labels.<name>] providers` list for that label is what picks the providers. [Labels](HUB.md#labels).
- **Intake label.** A label that asks the hub to claim an issue. [Claim](HUB.md#claim).
- **Lane.** One piece of work the hub tracks for an issue (coding, proof, review, research). [Outcomes](HUB.md#outcomes).
- **Cycle.** The hub's record for one issue from claim until it is finished or dropped. [Hub](HUB.md).
- **Slot.** A worktree-pool slot: a worktree the worker keeps for a task so the next run can reuse the prompt cache. It is not the host's coding, testing or research slots, which limit how many tasks of a kind run at once. [Cache](CONFIG.md#cache).
- **Held.** The task status `held`: one of its `after` dependencies failed, was cancelled, is itself held, or is gone, so it will not run until that is resolved. A dependency that is still open leaves the task queued, not held. [Status](USAGE.md#watching-and-steering).
- **Needs attention.** The task stopped and a person has to look. [Troubleshooting](TROUBLESHOOTING.md).
- **Drain.** Tell the hub to give a worker no new work. [Operate](hub-and-workers.md#operate).
- **Pause.** `atr pause` stops GitHub intake and the shadow and inbox pollers. [Usage](USAGE.md).
- **Heartbeat.** A worker's last successful `/status` read, or the report it pushes when `[hub_report]` is on. [Reports](hub-and-workers.md#reports-heartbeats-and-what-is-still-polled).
- **Shadow.** A read-only copy of a repo used to try a task without pushing. [Shadow mode](GITHUB.md#shadow-mode-read-only-token).
- **Proof.** A test lane, often on a simulator or emulator. [Loop count](CONFIG.md#loop-count-by-cost-proof-loop_count_).
- **Worktree.** The git checkout a task runs in. [How it works](HOW-IT-WORKS.md).
