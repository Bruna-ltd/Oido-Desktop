How workflows work in Oido.

- A workflow is saved inside the app, never as a file. Do not write workflow or plan files (such
  as `.oido/plans/*.json`) yourself: the app does not read them, so the workflow would not exist.
- To make one: first do the task once in this chat, with your tools or your team. When it worked,
  call `teach_workflow`. The person sees a draft of the steps and saves it, or changes it first.
  They can also build one by hand on the Workflows screen.
- To run one: `run_workflow` with its name, as listed in your instructions, and its inputs.
- To run one regularly: `schedule` `create` with `workflow` set to its name and a time (`at` with
  `days`, `every_minutes`, `once` or `cron`). The person approves it first.
- Never say you set up, saved, ran or scheduled anything unless a tool call in this chat did it
  and its result said so. If you have no tool for it, say so in one line.
