//! The JSON-RPC calls of the `agent-device` client: leasing a simulator and controlling it.

use std::time::Instant;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::agent::{Agent, AgentError, AgentResult, Command, set};
use super::lease::{Lease, LeaseError, LeasePool, Owner};
use super::simulators::{Simulator, Simulators};
use super::version_order;

const RPC_ERROR: i32 = -32000;
/// Demands that only a pool which creates devices could meet.
const UNSUPPORTED_DEMANDS: [&str; 5] = [
    "imageTag",
    "deviceMode",
    "deviceBaseline",
    "deviceNeeds",
    "physical",
];

#[derive(Deserialize)]
struct Call {
    jsonrpc: String,
    id: Value,
    method: String,
    params: Map<String, Value>,
}

/// Answer one call. An `Err` means that the body is not a call at all.
pub(super) fn answer(
    host: &dyn Simulators,
    leases: &LeasePool,
    body: &[u8],
) -> Result<Value, String> {
    let call: Call =
        serde_json::from_slice(body).map_err(|e| format!("unreadable JSON-RPC call: {e}"))?;
    if call.jsonrpc != "2.0" {
        return Err("only JSON-RPC 2.0 is spoken here".to_owned());
    }
    let result = match call.method.as_str() {
        "agent_device.lease.allocate" => allocate(host, leases, &call.params),
        "agent_device.lease.heartbeat" => heartbeat(leases, &call.params),
        "agent_device.lease.release" => release(leases, &call.params),
        "agent_device.command" => command(host, leases, call.params),
        other => Err(AgentError::new(
            "UNSUPPORTED_OPERATION",
            format!("xsim does not support the call {other}"),
        )),
    };
    Ok(match result {
        Ok(data) => {
            json!({"jsonrpc": "2.0", "id": call.id, "result": {"ok": true, "data": data}})
        }
        Err(error) => {
            let mut data = json!({"code": error.code, "message": error.message});
            if let Some(reason) = error.reason {
                set(&mut data, "details", json!({"reason": reason}));
            }
            json!({"jsonrpc": "2.0", "id": call.id,
                "error": {"code": RPC_ERROR, "message": error.message, "data": data}})
        }
    })
}

/// The owner in `scope`. Commands carry the session outside of it.
fn owner(mut scope: Map<String, Value>, session: Option<&Value>) -> Result<Owner, AgentError> {
    if let Some(session) = session {
        scope.insert("session".to_owned(), session.clone());
    }
    serde_json::from_value::<Owner>(Value::Object(scope))
        .ok()
        .filter(Owner::is_valid)
        .ok_or_else(|| {
            AgentError::invalid("A lease needs session, tenantId, runId, clientId and leaseId")
                .because("LEASE_SCOPE_REQUIRED")
        })
}

fn lease_json(lease: &Lease) -> Value {
    let owner = &lease.owner;
    json!({
        "session": owner.session, "tenantId": owner.tenant_id, "runId": owner.run_id,
        "clientId": owner.client_id, "leaseId": owner.lease_id,
        "backend": "ios-instance", "leaseProvider": "proxy",
        "deviceKey": format!("ios:mobile:{}", lease.simulator.udid),
    })
}

fn text<'a>(params: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    params.get(name).and_then(Value::as_str)
}

fn allocate(host: &dyn Simulators, leases: &LeasePool, params: &Map<String, Value>) -> AgentResult {
    let owner = owner(params.clone(), None)?;
    let is_ios = text(params, "platform").is_none_or(|name| name == "ios")
        && text(params, "backend").is_none_or(|name| name == "ios-instance");
    let demand = UNSUPPORTED_DEMANDS.iter().find(|name| {
        !matches!(
            params.get(**name),
            None | Some(Value::Null | Value::Bool(false))
        )
    });
    if let Some(name) = demand {
        return Err(AgentError::invalid(format!(
            "xsim lends the simulators that exist, so it cannot meet {name}"
        ))
        .because("device-spec-unsupported"));
    }
    let candidates = if is_ios {
        candidates(host.list()?, params)
    } else {
        Vec::new()
    };
    if candidates.is_empty() {
        let wanted = text(params, "device").or_else(|| text(params, "udid"));
        return Err(AgentError::new(
            "DEVICE_NOT_FOUND",
            format!(
                "This computer has no available iOS simulator called {}",
                wanted.unwrap_or("that")
            ),
        ));
    }
    let ttl = params.get("ttlMs").and_then(Value::as_u64);
    let (lease, reused) = leases
        .allocate(owner, ttl, candidates, Instant::now())
        .map_err(|e| match e {
            LeaseError::Busy(None) => AgentError::new(
                "DEVICE_IN_USE",
                "Another session is using this simulator. Release it there, or wait for its lease to end.",
            ),
            LeaseError::Busy(Some(user)) => AgentError::new(
                "DEVICE_IN_USE",
                format!(
                    "An agent outside this pool ({}) is using this simulator. Ask it to release the simulator \
                     (sim_control), or wait until it made no change for 5 minutes.",
                    user.label
                ),
            ),
            LeaseError::Failed(err) => AgentError::new("COMMAND_FAILED", err),
            LeaseError::Conflict => {
                AgentError::new("COMMAND_FAILED", "This lease ID is already in use")
                    .because("LEASE_ID_IN_USE")
            }
        })?;
    Ok(json!({"lease": lease_json(&lease), "reused": reused}))
}

/// Simulators that fit, best first: the newest iOS, and a running one before a stopped one.
fn candidates(mut all: Vec<Simulator>, params: &Map<String, Value>) -> Vec<Simulator> {
    let (model, udid) = (text(params, "device"), text(params, "udid"));
    let version = text(params, "osVersion").or_else(|| text(params, "os"));
    all.retain(|simulator| {
        model.is_none_or(|name| name.eq_ignore_ascii_case(&simulator.model))
            && udid.is_none_or(|id| id == simulator.udid)
            && version.is_none_or(|wanted| {
                version_order(&simulator.version).starts_with(&version_order(wanted))
            })
    });
    all.sort_by_key(|simulator| (version_order(&simulator.version), simulator.booted));
    all.reverse();
    all
}

/// The lease of `owner`, renewed.
fn held(leases: &LeasePool, owner: &Owner) -> Result<std::sync::Arc<Lease>, AgentError> {
    let now = Instant::now();
    let lease = leases.of(owner, now).filter(|lease| lease.renew(now));
    lease.ok_or_else(|| {
        AgentError::new(
            "UNAUTHORIZED",
            "This lease has ended or belongs to another session. Open the simulator again.",
        )
        .because("LEASE_NOT_FOUND")
    })
}

fn heartbeat(leases: &LeasePool, params: &Map<String, Value>) -> AgentResult {
    let lease = held(leases, &owner(params.clone(), None)?)?;
    Ok(json!({"lease": lease_json(&lease)}))
}

fn release(leases: &LeasePool, params: &Map<String, Value>) -> AgentResult {
    let lease = leases.of(&owner(params.clone(), None)?, Instant::now());
    if let Some(lease) = &lease {
        leases.release(lease);
    }
    Ok(json!({"released": lease.is_some()}))
}

fn command(host: &dyn Simulators, leases: &LeasePool, params: Map<String, Value>) -> AgentResult {
    if text(&params, "command") == Some("devices") {
        return Agent::devices(host);
    }
    let scope = params.get("meta").and_then(Value::as_object);
    let scope = scope.cloned().unwrap_or_default();
    let owner = owner(scope, params.get("session"))?;
    let lease = held(leases, &owner)?;
    let command: Command = serde_json::from_value(Value::Object(params))
        .map_err(|e| AgentError::invalid(format!("Unreadable command: {e}")))?;
    let mut agent = Agent {
        host,
        lease: &lease,
        state: lease.agent(),
    };
    // The lease may have ended while an earlier command was still running.
    if !lease.active(Instant::now()) {
        return held(leases, &owner).map(|_| Value::Null);
    }
    if command.name == "close" {
        let closed = match command.arg(0) {
            Some(app) => return agent.close_app(app),
            None => json!({"session": owner.session, "released": true}),
        };
        leases.release(&lease);
        return Ok(closed);
    }
    let result = agent.run(&command);
    // A boot can take a large part of the lease.
    lease.renew(Instant::now());
    result
}
