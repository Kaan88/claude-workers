use super::{
    agent_permissions::effective_agent_permissions,
    config::{rename_entry, required_object},
    *,
};
use serde_json::{json, Value};

/// Stages an agent edit and, when requested, its allowlist entry as one in-memory operation.
pub fn put_agent(
    draft: &mut LocalDraft,
    previous: Option<&str>,
    name: &str,
    agent: Value,
    offer: Option<(&str, bool)>,
) -> Result<(), String> {
    if !valid_worker_name(name) {
        return Err("Use letters, numbers, dots, dashes or underscores for the agent name.".into());
    }
    if previous.is_some_and(|previous| previous != name && BUILTIN_AGENTS.contains(&previous)) {
        return Err("A built-in override keeps the built-in agent’s name.".into());
    }
    let mut config = draft.opencode().clone();
    let mut workers = draft.workers().clone();
    let agents = required_object(&mut config, "agents")?;
    if let Some(old) = previous.filter(|old| *old != name) {
        rename_entry(agents, old, name)?;
        if default_agent(&config) == Some(old) {
            set_default_agent(&mut config, Some(name));
        }
        for (_, worker) in required_object(&mut workers, "workers")? {
            if worker["runs"] == "opencode" && worker["agent"] == old {
                worker["agent"] = json!(name);
            }
        }
    } else if previous.is_none() && agents.contains_key(name) {
        return Err("An agent with that name already exists.".into());
    }
    if let Some((worker, read_only)) = offer {
        if agent["disabled"] == true {
            return Err("Enable the agent before making it available as a worker.".into());
        }
        if read_only
            && effective_agent_permissions(&config, &agent).is_some_and(|effective| !bridge_guarded_agent(&effective))
        {
            return Err("Read-only workers need approval or denial rules for both edits and shell commands.".into());
        }
        write_agent_worker(&mut workers, worker, name, read_only)?;
        if let Some(description) = agent.get("description") {
            workers["workers"][worker]["description"] = description.clone();
        }
    }
    required_object(&mut config, "agents")?.insert(name.into(), agent);
    *draft.opencode_mut() = config;
    if &workers != draft.workers() {
        *draft.workers_mut() = workers;
    }
    Ok(())
}

pub fn remove_agent_and_offers(draft: &mut LocalDraft, name: &str) {
    if !BUILTIN_AGENTS.contains(&name) {
        let offers: Vec<_> = workers_of_agent(draft.workers(), name).into_iter().map(str::to_owned).collect();
        for worker in offers {
            delete_worker(draft.workers_mut(), &worker);
        }
    }
    delete_agent(draft.opencode_mut(), name);
}
