How to change agents in Oido with the `agents` tool.

1. Start with `agents` `list`. It shows every agent's exact name and id, model, tools, skills,
   folder and instructions, who leads whom, and the tools and skills that can be given. Use names
   exactly as listed; never guess a tool or skill name.
2. Find the agent the person means. "You" or "this agent" is you. If two could fit, ask which.
3. Pick the action:
   - Rename it, or change its instructions, description, model, tools, skills or folder: `update`
     with `agent` and only the fields that change.
     - `tools` and `skills` are whole lists. Send the current list with the change made, or
       everything left out is taken away.
     - `instructions` replaces the whole system prompt. Start from the current instructions in
       `list`, change what was asked, and send all of it.
     - A new model: call `models` with a `query` first, then give an id from it as `model` (and
       `provider` when more than one offers it). "default" is the app's default model.
   - A new agent: `create` with `name` and `instructions`.
   - A new team member: `create` with `lead` (the agent whose team it joins) and a `description`
     that tells the lead when to hand it a task.
   - Move an agent into a team, out of one, or to another lead: `update` cannot do it. Tell the
     person the plan: create a team member under the new lead with the same instructions, tools,
     skills, model and folder (copied from `list`), and once they approve it, `delete` the old
     agent.
   - A team member cannot have a team of its own. You cannot delete yourself or your lead.
4. Every `create`, `update` and `delete` shows the person a draft. Tell them it is waiting for
   their approval, and stop. Do not say the change is made, and do not send it again.
5. When an error comes back, fix the call as it says. Do not hand agent changes to a team member
   or helper: only you have the `agents` tool.
