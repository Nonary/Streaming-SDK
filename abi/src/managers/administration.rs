use super::*;
pub(super) struct Host {
    pub(super) operations: operations::Operations,
    pub(super) queue: Option<PackageUpdates>,
    pub(super) manager: Manager,
}

fn queue_error(error: host::state::StateError) -> Error {
    use host::state::StateError::*;
    let code = match error {
        Conflict => "conflict",
        InvalidValue => "invalid_value",
        InvalidKey => "invalid_argument",
        LimitExceeded => "limit_exceeded",
        Unavailable => "unavailable",
    };
    Error::failed(format!("{code}: {error}"))
}

pub(super) fn settings(error: SettingsError) -> Error {
    use SettingsError::*;
    let code = match error {
        InvalidSchema => "invalid_schema",
        InvalidValue => "invalid_value",
        AlreadyRegistered => "already_registered",
        UnknownPlugin => "unknown_plugin",
        Conflict => "conflict",
        LimitExceeded => "limit_exceeded",
        Unavailable => "unavailable",
    };
    Error::failed(format!("{code}: {error}"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Register {
    id: String,
    schema: Schema,
    #[serde(default)]
    peer_edits: PeerEdits,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Save {
    id: String,
    revision: u64,
    values: Values,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enable {
    id: String,
    revision: u64,
    enabled: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    action: Action,
    id: Option<String>,
}
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Policy {
    Automatic {
        revision: u64,
        mode: Mode,
    },
    Channel {
        revision: u64,
        id: String,
        channel: streaming_host_plugins::queue::Channel,
    },
}

impl Host {
    fn queue(&self) -> Result<&PackageUpdates> {
        self.queue
            .as_ref()
            .ok_or_else(|| Error::invalid("missing update inventory"))
    }
}

// Share the live job, queue policy, approval store and original HTTPS peer.
// This endpoint cannot access or re-export manager credentials or operations.
struct Queue(std::sync::Arc<PackageUpdates>);

pub(super) fn open_queue() -> Result<Box<dyn Endpoint>> {
    if crate::shared::shared_count() != 1 {
        return Err(Error::invalid("supply one queue capability"));
    }
    let queue =
        shared::<PackageUpdates>().ok_or_else(|| Error::invalid("missing queue capability"))?;
    Ok(Box::new(Queue(queue)))
}

impl Endpoint for Queue {
    fn call(&mut self, method: &str, input: &[u8]) -> Result<Vec<u8>> {
        if input.len() > host::state::MAX_VALUE_BYTES {
            return Err(settings(SettingsError::LimitExceeded));
        }
        queue_call(&self.0, method, input)
    }
}

fn queue_call(queue: &PackageUpdates, method: &str, input: &[u8]) -> Result<Vec<u8>> {
    match method {
        "updates.notices" => {
            let n = queue.notices();
            json(
                json!({"available":n.available,"failed":n.failed,"restart":n.restart,"busy":n.busy}),
            )
        }
        "updates.tick_at" => {
            queue.tick_at(parse(input)?);
            json(queue.status().map_err(queue_error)?)
        }
        "updates.status" => json(queue.status().map_err(queue_error)?),
        "updates.tick" => {
            queue.tick();
            json(queue.status().map_err(queue_error)?)
        }
        "updates.request" => {
            let Request { action, id } = parse(input)?;
            json(queue.request(action, id.as_deref()).map_err(queue_error)?)
        }
        "updates.set_mode" => {
            let result = match parse(input)? {
                Policy::Automatic { revision, mode } => queue.save(revision, mode),
                Policy::Channel {
                    revision,
                    id,
                    channel,
                } => queue.save_channel(revision, &id, channel),
            };
            json(result.map_err(queue_error)?)
        }
        _ => Err(Error::unsupported()),
    }
}

impl Endpoint for Host {
    fn share(&self, name: &str) -> Result<Shared> {
        match name {
            "operations" => Ok(self.operations.share()),
            "queue" => Ok(Shared::new(self.queue()?.clone())),
            "manager" => Ok(Shared::new(self.manager.clone())),
            "database" => Ok(Shared::new(self.manager.database().clone())),
            _ => Err(Error::unsupported()),
        }
    }
    fn call(&mut self, method: &str, input: &[u8]) -> Result<Vec<u8>> {
        if method == "operation.call" {
            return self.operations.call(&self.manager, method, input);
        }
        if input.len() > host::state::MAX_VALUE_BYTES {
            return Err(settings(SettingsError::LimitExceeded));
        }
        let m = &self.manager;
        match method {
            "register_builtin" => {
                let Register {
                    id,
                    schema,
                    peer_edits,
                } = parse(input)?;
                m.register_builtin_with_peer_edits(&id, schema, peer_edits)
                    .map_err(settings)?;
                json(())
            }
            "register_verified"=>update::register(m,input),
            "database.driver_dependencies"=>json(m.database().driver_dependencies().map_err(Error::failed)?.into_iter().map(|c|json!({"module":c.module,"publisher":c.publisher,"dependency":c.dependency})).collect::<Vec<_>>()),
            "catalog" => json(m.catalog().map_err(settings)?),
            "entry" => json(m.entry(&parse::<String>(input)?).map_err(settings)?),
            "snapshot" => json(m.snapshot(&parse::<String>(input)?).map_err(settings)?),
            "save" => {
                let Save {
                    id,
                    revision,
                    values,
                } = parse(input)?;
                json(m.save(&id, revision, values).map_err(settings)?)
            }
            "set_enabled" => {
                let Enable {
                    id,
                    revision,
                    enabled,
                } = parse(input)?;
                json(m.set_enabled(&id, revision, enabled).map_err(settings)?)
            }
            "updates.status" | "updates.notices" | "updates.tick" | "updates.tick_at"
            | "updates.request" | "updates.set_mode" => queue_call(self.queue()?, method, input),
            "installed_bundle" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Bundle {
                    id: String,
                    config: PathBuf,
                }
                let Bundle { id, config } = parse(input)?;
                let package = Package::bundle_named(&id, &config).map_err(Error::failed)?;
                json(package.installed_bundle().map_err(Error::failed)?)
            }
            _ => self.operations.call(m, method, input),
        }
    }
}
