# Amaterasu host SDK

Rust interfaces for Amaterasu plugins. The host grants network operations to trusted in-process plugins and routes versioned service calls between trusted built-ins, isolated workers and explicitly approved native providers.

Vibeshine alone decides whether a failure is critical enough to reject or end a stream. In the plugin lifecycle design, a developer can warn and allow a safe default, or decline the fallback and request failure with a registered reason explaining which requirement it would violate. Vibeshine can still use another provider that meets the requirement.

The current network SDK accepts a purpose for an operation and returns the host's decision when access is denied. It has no plugin-controlled stream refusal or fallback switch. Preserve the registered reason and audit ID when passing a denial to your caller. [Plugin lifecycle rules](AGENTS.md)

## Choose an extension point

| I want to | Start with | SDK feature |
| --- | --- | --- |
| Observe client requests or add permission checks | [Client hooks and guards](#extend-client-requests) | `interfaces` or `worker` |
| Publish a paired endpoint or change client discovery and launch preferences | [Client protocol](#extend-client-requests) | `interfaces` or `worker` |
| Observe a launch or recommend a controller or encoder profile | [SessionHooks](#customize-a-moonlight-session) | Base for native code, `worker` to publish |
| Inspect or transform frames, input, feedback or audio | [StreamHooks](#customize-a-moonlight-session) | Base, trusted native code |
| Check an external Root provider’s startup approval | [NativeApproval](#publish-a-native-root-provider) | `worker` |
| Offer a new operation to other plugins | [Method and Router](#share-a-typed-method) | `interfaces` for clients, `worker` for routers |
| Intercept an existing operation | [Typed layers](#share-a-typed-method) | `worker` |
| Invite ordered contributions or publish notifications | [Hook and Topic](#compose-plugins) | `interfaces` |
| Save a plugin-owned value across restarts | [JsonState](#persistent-module-state) | `json` or `worker` |

### Extend client requests

[Build and sign a client worker from the SDK archive](client-workers.md) with a matching Linux distribution. No host or web source checkout is needed.

A [listener](examples/client_listener.rs) uses [typed hooks](src/client/hooks.rs) to observe selected operations. The [example configuration](examples/client_listener.json) asks for encrypted discovery before the host looks up a paired certificate. Core sends an opaque device identifier only after it has verified the caller. A listener can request additional checks. It cannot establish trust or override a completed action.

The [Studio example](examples/client_extension.rs) adds a paired route, two device permissions and a required guard on Desktop launches. Declare mandatory checks in the [manifest](src/client.rs) so that Core can continue to evaluate them when a listener misses a deadline. [Device rules](src/client/access.rs) targeting the same operation must all pass. A [service route](src/client/routes.rs) additionally requires a grant to the verified provider for that interface and operation. Its request and reply bodies stay with the trusted local adapter.

The [Notes example](examples/client_text.rs) declares a connected text endpoint with separate read and write permissions. The host can use `ServiceGrant` to grant one method to each of two verified owners on a shared service. A worker never receives a desktop handle.

[Orchard](examples/client_primary.rs) replaces the default protocol. It defines an invitation verifier, QR parameter names, a launch URL, a JSON shortcut file and paired actions. The host checks the signed pairing transcript and retains command text. A device can list only the names pinned to its own connection. A configured shortcut runs only if it has not changed since launch.

[Workshop](examples/client_dialect.rs) runs alongside a primary. Declare public selectors and optional constant advertisements in the [manifest](src/client.rs). The provider can interpret a request, return conditional desktop tiles and use device and application settings. Its paired API has path captures, typed responses, ETags and a per-device profile cache. The host resolves games, sends cover art directly and applies ordinary catalog permissions to both paths.

A [paired preferences API](examples/client_profiles.rs) can call a [separate signed provider](examples/profiles_store.rs) for private storage. The [operator file](examples/client_profiles.json) grants reads and writes independently. Only the store gets private state. It partitions records by the verified caller and the device handle. A fresh host process with the same store and signature pins can still read the saved value. Remove the write grant to make it read-only.

Object routes such as Workshop's controller layout need a device rule that defaults off. Set a request size and a response limit of at most 1 MiB. Use the complete bytes in `ActionRequest.body` and return `Action::Respond`. The worker router handles framing on the separate `segment` method. The `action` layer still runs once and can see the operation and size. A layer that processes the bytes must also be configured for `segment`. No fragment grants access to a filesystem, USB device or socket.

Use [ObjectHeaders](src/client/http.rs) for bounded transfer metadata. For example, Workshop declares a numeric origin and a hexadecimal SHA-256 on upload. Each declared number or digest must occur exactly once on input. The host checks the digest before handing over the bytes. The provider receives the origin in `ActionRequest.numbers`. It can return approved unsigned numbers in `Response.numbers`. The host adds the digest of the actual response bytes, including responses that contain only part of an object. The digest checks content integrity and never grants access. Use separate authorization for reads and writes.

On hosts supporting conditional Object writes, add `"If-Match"` to `ObjectHeaders.request_numbers` on a POST, PUT, PATCH or DELETE. For example, the header `If-Match: "7"` supplies `Some(&7)` from `request.numbers.get("If-Match")`. The declared name is the map key. Only a single strong quoted decimal `u64` is accepted. Leading zeros except `"0"`, weak tags, duplicates, lists, wildcards and missing values fail before the callback. Check the revision and modify your resource in one transaction. Return the new unquoted revision in `Response.etag` or an explained `Action::Problem` for a stale write. Hosts that do not recognize this declaration reject the manifest.

[Slate](examples/client_menu.rs) supplies an independently installed [session menu](src/client/controls.rs). A distribution can choose a menu, a primary and multiple dialects and extensions separately. The manifest owns its wire IDs, UUIDs, aliases, titles and visibility keys. The host supplies a snapshot without giving the menu a session handle. Return only declared entries and let the host check their eligibility and any later request. Input-only streams may use the SDK [blank frame source](src/stream/blank.rs). The menu never owns screen leases.

Build the eight examples with `cargo build --locked --features worker --example client_listener --example client_extension --example client_text --example client_primary --example client_menu --example client_dialect --example client_profiles --example profiles_store`. Use `client::worker::listener` for a standalone participant and `client::worker::router` for a provider of `vibeshine.client-protocol/2`. Both validate the host caller. Trusted embedders use the same `Listener` and `Protocol` traits. Every handler must settle its own `Decision`. A completion hook cannot confer success on an earlier call.

#### Moving from 0.6 to 0.7

The client protocol stays at major 2. The new declarations are optional and omitted from the wire when unused. Rebuild the host, worker and any layers that decode these messages before opting in. For Rust struct literals, fill unused fields of `Manifest`, `Plan`, `ObjectHeaders` and `ActionRequest` with `..Default::default()`.

* To condition a quit on a game ID, include a public field in `Manifest.query` and name it in `Manifest.cancel_app_key`. A primary or dialect may bind it. The host checks any supplied value on `/cancel` against the current game, regardless of protocol selection. Absence keeps ordinary behavior. The field cannot grant permission or identify a particular run of the same game. Use `announcements` for your own discovery flag.
* To distinguish uploads with identical bytes, put the allowed values for a public application header in `ObjectHeaders.request_choices`. For example, declare `X-Sample-Result` with `gone` and `changed`. Read `request.choices.get("X-Sample-Result")`. Absence is distinct from either value. Duplicates and unknown values fail before delivery. Values are case-sensitive, with 1–16 alternatives per name and 1–64 ASCII letters, digits or characters from `._-+/;=` per alternative. Your worker decides which uploads require a value.
* For a GET that needs a request ID in its reply, include the public field in `Manifest.query` and set `ObjectHeaders.echo_query` to `Some(QueryEcho { field: "sample".into(), header: "X-Sample-Id".into() })`. The host requires one identifier of 1–64 ASCII letters, digits, dots, underscores or hyphens. It copies the decoded identifier from that request into the successful reply. The worker cannot supply an alternate value. This correlation provides no authentication. Choices and echoes share the eight-name budget with numeric fields in their respective directions.
* To use a peer's parity preference from the first picture, declare an `Agreement::Unsigned` in a launch channel and set `Plan.repair_from` to `Some(NegotiatedValue { channel, key })` naming that channel and input. The existing default-off `operations::VIDEO_PLAN` grant is required. All predicates on that channel must match. Only 5–50 percent on standard video is supported. Missing or invalid inputs leave `video.repair_percent` or the standard setting in effect. To account for repair in the configured bitrate, also supply a matching rate rule in `Plan.rates`. The host keeps minimum shard counts, codec policy and bitrate limits. The worker never runs inside RTSP.

#### Moving from 0.5 to 0.6

A primary protocol or dialect can declare `Target::LiveStreams` on a paired GET with a separate device rule that defaults off. The host checks discovery and viewing permission. Rebuild workers and decoding layers with 0.6 to use this target on client protocol major 2. Existing manifests receive the same inputs as before. Allow for the new enum variant and use `..Default::default()` in request fixtures.

Read `ActionRequest.streams` in the ordinary action callback and return a short `Reply` or `Respond`. Each key is the opaque connection from `StreamUpdate` for one live PLAY of this provider and certificate. The value gives the prepared stream format and HDR selection after fallback. An empty map is normal. The read excludes pending and paused streams, other devices and other protocols. A change of membership during the callback can invalidate the response. A fresh GET can retry.

For a per-device history, copy `Request.device_handle` into the active profile's private context, opt into `Plan.observe_stream` and join notifications by connection. Use a fresh read to reconcile missed events. Keep labels, counters and diagnosis in the worker. This read provides no authority to change a stream.

#### Moving from 0.4 to 0.5

The client interface remains at major 2. Existing manifests keep their previous behavior. Rebuild the worker and any decoding layers with 0.5 before opting into these capabilities. Update exhaustive Rust matches and use a default for unused fields when building an `ActionRequest`.

* For a permission summary use `Target::Availability` on a paired GET with its own default-off device grant. Return a short `Action::Reply` or `Action::Respond`. The host applies discovery checks, then populates `ActionRequest.available` using the same calculation as `DiscoveryFacts.available` for this provider. Check for standard operation names such as `operations::KEYBOARD` and your own declared operations. Other providers can narrow the result. A service must also be available. The result cannot authorize a future call, confirm a connected channel or identify a participant. Ordinary actions get an empty set.
* Choose `Target::Datagrams` on a connected, default-off `Source::FrameSent` route with zero input. The worker receives `frame` and [datagrams](src/client/datagrams.rs) together. Use each packet's wrapping sequence, UDP payload length, repair flag, picture type and successful send interval to correlate a peer's reports. Granted negotiated inputs can also carry `received_ns` on the same connection clock, sampled before action queueing. The times measure local work. No payload, guaranteed sample rate or remote arrival time is provided. Keep only the history you need. Return `Action::Idle`.
* Use an exact, nonempty `Source::Negotiated` layout with a matching byte limit, an explicit default-off grant and a Handler or Adjust target for incoming standard loss reports (`0x0201`) or optional `0x010x` inputs. The host keeps `0x0100`, `0x0109`, `0x010b` and `0x010e`. Register each supported length separately. The plugin parses the bytes. The connection must negotiate the channel.
* On a negotiated `Source::Interval` route with `Target::Adjust(kind)`, use `Action::Idle` or propose one adjustment of that kind. A timer can react to stale input even when no further report arrives. It cannot publish a control message under this grant.
* On a GET Object route set `ObjectHeaders.byte_ranges` to accept one HTTP byte range. Resolve `ActionRequest.range` against the current representation length with `ByteRange::resolve`. Read a bounded prefix of that interval. Return a binary `Response` with `Success::Partial { length }`, where `length` is the whole object size. The host calculates the returned interval from the request and actual body. An unsatisfiable range needs an explained `ProblemStatus::RangeNotSatisfiable { length }`. No raw headers or file access are granted. A request without a range still needs a complete response within the route limit.
* On a connected HTTP write with `Target::Adjust(kind)`, `Action::Adjust` still queues a request and returns an empty 202. `Action::AdjustAndRespond` accepts a small JSON or text reply without extra metadata. Choose `Success::Accepted` to return 202 on submission or `Success::Ok` for 200 only after the adapter confirms the exact requested value within 500 ms. A lost, different or late result cannot confirm that reply. A 503 does not imply rollback. Read `tuning` before deciding how to proceed. Use an explained `Action::Problem` for a failed precondition before submission. For a valid report that needs no change, use `Action::Respond` with a small JSON or text 200.

#### Migrating from 0.3

SDK 0.4 changes the serialized client request, manifest, plan and response contracts. Rebuild and sign the client worker and its interface layers, then select major 2 in the operator configuration. A standalone `client.<stage>.v1` listener keeps its existing hook version. A client worker compiled against major 1 cannot provide major 2. A network client still speaks its original wire protocol.

* Describe the proof field and transcript with `InvitationProof`. Provide `PairingLink` and `Shortcut` layouts in `Console.links` for generated links and downloads. Only a primary provider may own these global settings. Device-specific legacy preferences belong in the device schema and arrive in `Request.attributes`.
* A primary or dialect can declare `Manifest.viewer` to bind a public query field to a view-only join. A paired device with catalog and view permissions can receive `DiscoveryFacts.live` for a visible, playing source. The host checks the requested role before calling the provider. Only an authorized join to that active game can succeed. A worker failure cannot promote a viewer to a regular launch.
* Use `Target::Catalog` for pages or `Target::Library` for a complete library up to 1 MiB. Both require a separate default-off grant and the ordinary catalog permission. A Library route can use GET or POST. A POST may supply a lookup body up to 8 KiB. Parse it with `ActionRequest::json` if the protocol uses JSON. This does not authorize launch or edits. Read `ActionRequest.catalog` and return `Action::Respond`. A complete read either supplies every eligible entry or fails before the handler. `Manifest.catalog_fields` can select up to 16 public application fields with a combined maximum encoded size of 1 KiB. A game may include a stored cover revision. Image data requires a separate `Target::Cover` grant.
* To explain an application error on a Handler, Adjust, Catalog, Cover, Library or Object HTTP route, return `Action::Problem` with a `ProblemStatus`, a JSON object up to 8 KiB within the route's reply limit, and a `Degrade` warning. The host reports a failed operation. This action cannot create a host authorization or stream decision.
* Keep counters, windows and signal interpretation inside your provider. For encoder output, trusted native providers can use `StreamHooks::encoder`. For pictures submitted to the local socket, a signed protocol may register `Source::FrameSent` with a connected `Target::Handler`, no body and a default-off grant. Return `Action::Idle`. The [Workshop example](examples/client_dialect.rs) uses `ActionRequest.frame` and an opaque connection handle to maintain its own count.
* A submission reports a wire index, RTP timestamp and sequence range. These wrap. A slow handler can miss notifications because only one may be pending for the connection. Incomplete submissions are omitted. Client reception and display need independent evidence. Use negotiated input to interpret a peer's own reports. Adjustments and outgoing messages require separate grants.
* For encrypted controls select `ControlDelivery::Unsequenced` (up to 1,024 bytes), `Sequenced(n)` or `Reliable(n)`. Use available ENet channels 1 through 47 for ordered output. Channel 8 is reserved while waveform feedback is active. A `Target::Packet` with an explicit device rule can handle an occasional negotiated message through 60 KiB. The SDK reassembles worker frames before calling the provider once. The transport owns fragmentation and retry.
* Schedule occasional messages with `Source::Interval` on a negotiated channel. Use a separate default-off operation, no body and a 250 to 60,000 ms period. Return `Action::Idle` when nothing changed or `Action::Emit` for a declared output on the same channel. Missed intervals are never replayed. See the [Workshop example](examples/client_dialect.rs).
* Declare the public query inputs, target and display keys. The primary receives requests by default. An additional dialect must specify selectors. Use `Profile.remember` or list distinctive successful operations in `Manifest.remember_on` to associate later requests with that provider. This is a hint and never grants access.
* Handle new [route types](src/client/routes.rs) and [HTTP representations](src/client/http.rs). Prefer `..Default::default()` for unused optional fields. Existing text services may keep `Service::invoke`. Implement `respond` for typed bodies. A device handle is private to one provider. A connection handle changes on a new PLAY.
* Use [Channel](src/client/launch.rs) to advertise bounded SDP attributes and require up to eight simultaneous predicates on each channel. Match exact values, version tokens, nonzero feature masks or bounded unsigned decimal values. Only a successful unsigned check on a fully accepted channel makes that value available in `negotiated`. The host retains transport metadata and secrets. Bind control kinds, optional exact sizes and permitted outputs before the handshake. On a connected route `Action::Emit` queues a small message. Only the host knows the peer and encrypts it. Use stream hooks for media work.
* A launch plan may supply `InitialVideo` after the device explicitly grants `operations::VIDEO_PLAN`. Declare a rule that defaults off. Standard encoders can receive a lower ceiling between 128 and 100,000 kbit/s and a parity preference between 5 and 50 percent. The host first validates the client's own ANNOUNCE, preserves parity floors and omits these preferences for codec-specific transports. A live change requires a separate route grant. A negotiated feedback callback may return `Action::Idle` for a valid report that needs no change.
* A declared live adjustment requires device permission. An accepted request is queued. Query `ActionRequest.tuning` to distinguish acceptance, a confirmed applied value and a change without confirmation. HTTP 202 alone cannot establish that an encoder applied the request.

### Customize a Moonlight session

An embedding host registers a `session::SessionHooks` implementation with `Pairing::with_session_hooks`. A signed Linux or Windows worker can publish the same implementation with `session::worker::publish`. The [controller example](examples/session_hooks.rs) includes a read-only session query, editable profile settings, a connection counter and explanations for unavailable features. Its [operator configuration](examples/session_hooks.json) selects both methods. Build it with `cargo build --locked --features worker --example session_hooks`.

```rust
use vibeshine_sdk::{
    lifecycle::ProviderContext, outcome::Decision, session::{SessionHooks, StreamInfo, StreamPlan},
    stream::ProviderResult,
};

struct GentleRumble;

impl SessionHooks for GentleRumble {
    fn prepare(
        &mut self, stream: &StreamInfo, _: &ProviderContext, decision: &mut Decision,
    ) -> ProviderResult<StreamPlan> {
        decision.fulfill(Ok(StreamPlan {
            rumble_percent: stream.controller.then_some(70),
            ..Default::default()
        }))
    }
}
```

`prepare` receives negotiated metadata at PLAY. A plan is optional. The host checks each field and takes the first valid value in registration order. Use `StreamPlan::merge` to combine suggestions with those same rules and `encoder::valid_preference` to check a backend name before suggesting it. A resume has a new `generation` and keeps its `session_id`. Both IDs are local to the host process. Use `event` to observe activation, transport readiness, pause, abort, release and application changes. The application retains its original launch generation across resumes. Match non-exhaustive phases with a wildcard. A listener can miss a notification. On a supporting broker, call `session::CURRENT.call(services, &())` to reconcile the active attempt, retained game and latest application observation.

On Linux, a client graph can read this snapshot without registering a listener. Grant `vibeshine.session` major 1 operation `current` to the requesting worker and use the [worker connection](examples/session_hooks.rs). The snapshot has one active slot and one retained slot. It cannot supply caller-relative ownership, enumerate simultaneous participants or authorize actions on a device's behalf.

For full-speed native callbacks, implement `session::StreamHooks` and use `Pairing::with_stream_hooks`. The host creates fresh hooks on each provider thread, including after a device reopen. The application callback attaches resources to the original authorized launch. Register their releases with `ProviderContext::defer_cleanup`. Do work that can block on a bounded [helper](#provider-helpers-and-cleanup).

```rust
use vibeshine_sdk::{
    lifecycle::ProviderContext, session::{StreamHooks, StreamInfo},
    stream::{FeedbackHooks, InputHooks},
};

struct Controller;
impl StreamHooks for Controller {
    fn input(
        &self, info: &StreamInfo, _: &ProviderContext,
        input: &mut InputHooks, feedback: &mut FeedbackHooks,
    ) {
        if info.controller {
            input.push(|mut event, next, _| {
                if event.controller_slot() == Some(0) {
                    event.adjust_sticks(1200, false, true);
                }
                next.call(event)
            });
            feedback.push(|(), next, _| {
                let mut messages = next.call(())?;
                for message in &mut messages {
                    message.effect.attenuate(75, 60);
                }
                Ok(messages)
            });
        }
    }
}
```

Use `before` to inspect input, `after` to inspect the result, or `push` to wrap the operation. The first registered handler runs first on entry and last on return. `append` installs a whole group inside earlier ones. Calling `next.call` consumes the continuation. Preserve the downstream disposition on a transparent pass-through. A replacement or degraded outcome needs its own decision. Treat `Ok(None)` as ordinary idle when the provider contract allows it. Audio hooks receive encoded Opus packets. Keep their clock and packet duration intact. Capture and encoder hooks receive owned frames. Respect their fences, format and retention rules.

## Declare a provider or permission request

Amaterasu registers trusted core modules directly in the host. They run with the host's OS identity and need no worker privilege declaration. Keep their native provider callbacks and resource ownership checks. For a third-party package, use the signed worker contract below. A `root` request cannot turn a package into a built-in.

Trusted Windows distributions can group [desktop providers](src/session/desktop.rs) under a single module ID at registration. A managed desktop supplies launch, desktop creation, controllers and job limiting together. Use ordinary `StreamHooks` for chainable filters. Keep physical resource acquisition and release in the provider lifecycle.

The `interfaces` feature exposes [privileges::Request](src/privileges.rs). Validate the request, include it under `privileges` in a v2 manifest, then sign the entire package. Choose `user` (the default) for ordinary access or `admin` for specific host-mediated operations. Both run in the sandbox. The sandbox cannot activate a `root` package.

List each operation once. A required operation must be available and approved for launch. Omitted optional grants leave the rest of the worker usable. For example, this consumer needs a display service and can use private storage when available.

```json
{
  "version": 2,
  "drivers": [],
  "privileges": {
    "level": "user",
    "required": [{"interface":"example.display","major":1,"operation":"create"}],
    "optional": [{"interface":"vibeshine.worker","major":1,"operation":"state"}]
  }
}
```

Use the reserved `vibeshine.worker` major 1 interface to request `state`, `settings`, `protected` (Admin only in the sandbox), `network`, `encoder`, `observe`, `frame_plan`, `audio_plan`, `input_plan`, `gamepad_plan`, `launch_plan` or `process`. The host controls concrete resources such as network peers and encoder devices. For outbound service calls, use the actual service identifier, major version and operation.

With the `worker` feature, read the launch snapshot once. Older worker contracts return `None`. An invalid snapshot returns an error.

```rust
# #[cfg(feature = "worker")]
# fn private_storage_available() -> Result<bool, vibeshine_sdk::interfaces::InterfaceError> {
use vibeshine_sdk::privileges::{EffectiveGrants, WORKER_INTERFACE, WORKER_MAJOR};

let snapshot = EffectiveGrants::from_env()?;
let can_store = snapshot.as_ref()
    .is_some_and(|grants| grants.allows(WORKER_INTERFACE, WORKER_MAJOR, "state"));
# Ok(can_store)
# }
```

Treat the snapshot as a hint for optional features. It describes the policy revision at activation. The broker enforces access independently. Handle denial or channel closure if an operator revokes access during a run.

### Publish a native Root provider

A third-party Root provider runs in a separate process with the privileged host's OS authority. Its broker operations can be limited and revoked. It can still use the account's full native access outside those channels. An empty operation list therefore grants no broker calls but still requires full trust. Use User or Admin when the host can mediate the requested work.

Build the [native provider example](examples/native_provider.rs) with `cargo build --locked --features worker --example native_provider`. The example returns a fixed stick deadzone through the ordinary `session.prepare.v1` callback so the operator can verify an observable result without opening a device. Ordinary controller plugins can use the [User gamepad plan](#propose-settings-for-an-authorized-stream).

1. Package the executable with the [v2 Root manifest](examples/native_provider.manifest.json) and sign the whole package as `example.native`.
2. The operator selects `"execution": "root"` on the provider in the [session graph](examples/native_provider.json). A mixed graph on a Linux root host also needs a dedicated non-root `worker_account` for sandboxed workers.
3. A local administrator reviews and explicitly approves the deployment. Amaterasu requires the matching `--trust-root-plugin` startup pin on an already privileged host. Changing the package or deployment, or revoking and approving again, requires a fresh pin.

To test a layer, sign the same bytes separately as `example.native.layer`. Register that package under the provider's `layers` with `"execution": "root"` and `"operations": ["prepare"]`. The layer forwards the original typed call and result. Review the resulting graph and supply a separate pin for each role. Withdrawing the layer blocks that operation even while the provider is approved.

Read `privileges::NativeApproval::from_env()` once in the provider. Its [startup snapshot](src/privileges/native.rs) reports the verified owner, complete artifact digest, approval revision and broker operations. The sandbox's `EffectiveGrants` type continues to reject Root. Treat missing or malformed native metadata as an initialization failure for a Root-only provider. The environment is for discovery only and cannot prove approval or OS privileges. Keep cleanup bounded and handle revocation even after successful startup.

### Compare the three privilege levels

Build [qualification_prepare](examples/qualification_prepare.rs) with `cargo build --locked --release --features worker --example qualification_prepare`. The Windows host's `mixed_authorities` test signs the same image separately for User, Admin and Root. It checks the startup metadata, reads the approved session snapshot only on the Admin resume probe, and returns the same stick deadzone on every timed call. The host runner in `scripts/qualify_windows_plugins.ps1` also checks that an ordinary desktop user cannot approve Root. Use the fixture only in a disposable test deployment.

## Log a plugin failure

When a decision removes, skips or reduces a requested feature, log it where the decision is made. Tell the user what happened, what caused it and what they will experience. This applies even when the operation returns success. For example, a display plugin that has established a lookup timeout and decided to continue without a screen can report the following warning.

```rust
use vibeshine_sdk::logging::Logger;

fn continue_without_virtual_display(logger: &Logger) {
    let _ = logger.log_warning(
        "Could not start the virtual display",
        "Display lookup timed out",
        "No virtual screen will be provided for this request.",
    );
}
```

Describe the effect the component can verify. If another provider might still recover the feature, say which fallback will be attempted. Report its result when known. For operation names, machine-readable actions and audit correlation, use `record_warning(Warning::new(warning, reason, outcome).for_operation(operation, action).with_audit_id(id))`. Log a persistent disablement once, at the transition. Keep credentials, request bodies and user content out of all three fields.

For routine messages use the levels `trace`, `debug`, `info`, `warn`, `error`, and `fatal`, or call `log` with a `Level`. Each method returns an I/O result. Messages must be single-line and at most 512 bytes. Use the structured warning above when a user-requested operation is refused, degraded, skipped, or handed back to core so its cause and outcome are available.

```rust
use vibeshine_sdk::logging::{Level, Logger};

fn report_ready(logger: &Logger) {
    let _ = logger.info("Capture provider is ready");
    let _ = logger.log(Level::Debug, "Capture format was negotiated");
}
```

The default base SDK includes the logging API. A loader can supply `Logger::stderr(plugin_id)` or use `Logger::with_diagnostics` to receive structured events. Workers use `logging::worker::logger()`. The host declares support for structured warnings with `VIBESHINE_STRUCTURED_WARNINGS=1` and for leveled records with `VIBESHINE_LOG_LEVELS=1` in its isolated worker environment. Older hosts and existing `Logger::new` sinks receive one readable failure record containing all three warning facts. Older hosts drop generic leveled records. The summary, reason and outcome together must fit the existing 512-byte single-line reason limit including separators. Logging errors leave the original operation result intact.

Embedders upgrading the SDK must update exhaustive matches on `Diagnostic` to handle the new `Diagnostic::Log(record)` variant. Its `LogRecord` carries a `Level` and message. A structured sink can forward that record to its logging backend or choose how to filter it. `Logger::new` continues to accept its existing failure-only sink and drops generic leveled records.

## Discover an installed library

Trusted native providers implement `library::LibraryProvider` to enumerate installed games and tools and return optional artwork on demand. Route each ID back to the provider that issued it. The last-played time is in Unix seconds. Treat installation and source paths as descriptive metadata. Launching an entry requires a separately authorized application operation.

Set `LibrarySnapshot::coverage` to `Complete` only after inspecting the inventory. Return `Partial` with the entries you could verify when a library is unreadable, or `Absent` when no library is available. Explain either outcome through the scoped logger and the call's `Decision`. A host can import verified entries from a partial scan. Inferring removals requires a complete scan.

Return bounded PNG, JPEG or WebP bytes for artwork. The provider resolves the ID against its own sources. A missing optional image is an ordinary result. Explain failures on the artwork call and preserve the decision if diagnostic delivery fails. The host verifies the type and size and decodes the image before serving it to a client.

## Observe Virtual Screen capture

Enable `worker` and publish an `Observation` handler with `interfaces::capture_observer::publish`. The worker receives the selected virtual connector and an attempt number before capture, then frame metadata, no frame, or capture failure. Mark the decision fulfilled after handling the notification and return `Ok(())`. Keep the handler brief and use `publish_with_context` to provision bounded helpers and cleanup. The host owns the selected source, buffer leases, and capture result. [Capture observer API](src/interfaces/capture_observer.rs)

## Network operations

| Method | Capability |
| --- | --- |
| `connect_tcp` | Read and write a TCP connection to an approved IP address and port. |
| `connect_udp` | Send and receive datagrams on a socket connected to an approved IP address and port. |
| `serve_rtsp` | Listen for RTSP/1.0 control connections on an approved address and port. The host checks the peer IP before handing a connection to the plugin. |

Pass a `Purpose` describing why the plugin needs the operation. Use log-safe text and keep credentials and user data out of it. Vibeshine records the plugin identity, operation, endpoint, purpose, verified evidence, registered reason and decision. A denied operation returns the reason code and audit ID. An I/O failure during setup returns the separate I/O audit ID.

```rust
use std::error::Error;
use std::io::Write;
use std::net::SocketAddr;
use vibeshine_sdk::network::{Network, Purpose};

fn query_status(network: &dyn Network, peer: SocketAddr) -> Result<(), Box<dyn Error>> {
    let purpose = Purpose::new("Query status from the preview service")?;
    let mut connection = network.connect_tcp(peer, &purpose)?;
    connection.write_all(b"status\n")?;
    Ok(())
}
```

## Serving RTSP

Call `serve_rtsp` to acquire a listener and poll with `try_accept`. Each admitted connection has a `serve_next` method that reads one request and writes the handler's response. `serve_next` returns `false` on clean EOF. Schedule it where blocking I/O is appropriate. The host owns RTSP socket I/O, request framing, CSeq and Content-Length. The handler supplies response headers and a body for a successful reply. The first release supports persistent TCP control connections with bounded messages and I/O deadlines. RTP media transport, RTSPS, and application-defined refusal statuses are outside this release. [RTSP/1.0 specification](https://www.rfc-editor.org/rfc/rfc2326).

```rust
use std::error::Error;
use std::net::SocketAddr;
use vibeshine_sdk::network::{Network, Purpose};
use vibeshine_sdk::rtsp::{RtspRequest, RtspResponse, RtspServer};

fn open_preview(network: &dyn Network, bind: SocketAddr) -> Result<Box<dyn RtspServer>, Box<dyn Error>> {
    let purpose = Purpose::new("Serve preview controls to approved clients")?;
    Ok(network.serve_rtsp(bind, &purpose)?)
}

fn poll_once(
    server: &dyn RtspServer,
    reply: &mut dyn FnMut(&RtspRequest) -> RtspResponse,
) -> Result<(), Box<dyn Error>> {
    if let Some(mut connection) = server.try_accept()? {
        while connection.serve_next(reply)? {}
    }
    Ok(())
}
```

The networking traits run in trusted host services and cooperative in-process plugins. On Linux, isolated providers and consumers can enable the `worker` feature and use an outbound `StreamingSender`. Supply the negotiated peer and purpose when opening the sender. The host checks the package grant for this exact protocol, IP and port and retains the socket. Each subsequent send writes one UDP datagram or one TCP chunk. The packet channel is independent of worker state, provider calls and diagnostics.

```rust,no_run
# #[cfg(all(target_os = "linux", feature = "worker"))]
fn send_video(peer: std::net::SocketAddr, packets: &[Vec<u8>]) -> Result<(), Box<dyn std::error::Error>> {
    use vibeshine_sdk::network::{Purpose, streaming::{StreamingSender, Transport}};
    let video = StreamingSender::connect(Transport::Udp, peer, &Purpose::new("Send video")?)?;
    for packet in packets {
        video.send(packet)?;
    }
    Ok(())
}
```

Keep the sender open across packets. An open refusal carries the host's registered reason and audit ID. A successful send confirms that the host socket accepted the bytes.

Run `cargo test --offline --locked` in this repository to check the base SDK. The `json` feature adds settings serialization, `interfaces` adds typed calls and includes `json`, and `worker` adds process-side APIs and includes `interfaces`. The `lifecycle-tests` feature adds development fixtures independently of those capabilities. CI tests each of these configurations with `-p vibeshine-sdk` and tests the complete workspace with `--all-features`.

## Publish functions other plugins can call

A plugin author ships two artifacts. The **provider executable** implements a versioned interface. The **client crate** defines the Rust methods, request types and return types that other developers import. Publish the interface ID, supported versions, operations and client crate location in the plugin documentation. Cargo builds the consumer using the client crate alone. At runtime the host resolves its approved provider.

The [example client crate](examples/plugin-interfaces/display-client/src/lib.rs) defines `DisplayClient::create`, `resize` and `release`. The [consumer](examples/plugin-interfaces/consumer/src/main.rs) imports those methods through a Cargo dependency. The [provider](examples/plugin-interfaces/provider/src/main.rs) implements them using in-memory display handles. You can build just the consumer from this SDK checkout:

```sh
cargo build --locked -p example-display-consumer
```

To expose your own API:

1. Choose a stable interface ID such as `example.virtual-display`. In your client crate, enable the SDK's `interfaces` feature. Define ordinary public Rust methods around `interfaces::call` with your own serializable input and reply types. Set the provider descriptor’s `client_crate` field to the package name for runtime discovery. Each call specifies an interface ID, exact major version, minimum minor version and operation name.
2. In your provider executable, enable `worker`. Call `interfaces::worker::publish` with the descriptor and handler. Decode the request using `Invocation::decode` and return a typed reply with `worker::encode`. Use the host-supplied `Invocation::caller` to check ownership of provider-created resources. A handler error becomes `ProviderFailed`. Encode domain-specific outcomes in your reply type when callers need to distinguish them.
3. Consumers enable `worker`, add your client crate to Cargo, and pass `&Worker::stdio()` to your client constructor. `Services::resolve` reports the client crate name, installed minor version and operations visible to this caller. The host checks each call independently, including calls made without discovery.
4. Add new operations under a new minor version and set the new method's minimum accordingly. Use a new major version for breaking changes. Installed providers, operator grants and Cargo dependencies have independent lifetimes.

The host can return `Denied`, `MissingProvider`, `IncompatibleVersion` or `UnknownOperation` before dispatch. A concurrent call to an occupied provider can return `Busy`. An interrupted call can return `Unavailable` after a side effect has happened. Retry a modifying operation only when the plugin's own protocol makes that safe.

Typed client crates can use `interfaces::call_reported` when their consumers
need the provider's disposition, cause, or audit ID. A reported call returns
the decoded provider result with its decision. Incompatible payloads, dispatch
failures, and missing host support return a local interface error. A worker can
check `Worker::supports_reported_invocation` before selecting this route. The
existing `call` and `invoke` methods continue to return the ordinary result.
Check support before choosing the call method so a transport error does not
cause a second invocation.

A one-shot consumer uses `Worker::stdio()` for interface calls and its private state store. A provider or layer reserves stdio for serving. On Linux and Windows, when explicitly granted outbound calls or ordinary state, use `state::worker::private()?` inside that worker. This second channel shares an exchange lock with worker settings. Each call carries up to 64 KiB of serialized application data in each direction. The host activates outbound routes after assembling the complete graph. Call dependencies from handlers after startup.

The SDK opens the private channel once, on first use. Linux workers receive an authorized Unix socket. Windows workers use two inherited pipe handles that the launcher assigns to the AppContainer process. The same broker protocol applies on both platforms. Use the SDK helpers instead of reading or writing the handles. Missing grants or a lost channel leave the operation unavailable. The worker can explain the loss and continue serving other requests. Network streaming and direct encoder channels remain Linux-only.

### Request an assigned display

The [Admin consumer](examples/admin_display.rs) requests `interfaces::display::PREPARE` and returns the resulting lease with `RELEASE`. Declare both operations on `vibeshine.display` major 1 as required in the signed Admin manifest. The operator assigns one output and mode, grants both operations and approves the package locally. The worker stays isolated on Linux and Windows. It passes no selector and receives no access to pixels. Only the original service channel can release its lease. Closing that channel also initiates cleanup.

### Share a typed method

Define a `Method<Input, Output>` constant in a client crate. A method carries a name and schema. Authority comes from the host's operation grant. `available` checks visibility, `call` returns a typed result and `call_reported` keeps the provider's decision. With a grant for `vibeshine.catalog/1 list`, `interfaces::catalog::discover(services)` iterates over the descriptors visible to that caller.

```rust
# #[cfg(feature = "worker")]
# mod example {
use vibeshine_sdk::interfaces::{InterfaceError, Method, worker::{Router, layer}};

pub const DOUBLE: Method<u32, u32> = Method::new("example.math", 1, 0, "double");

pub fn provider() -> Result<Router<'static>, InterfaceError> {
    let mut router = Router::new("example.math", 1, 0).with_client_crate("example-math");
    router.add(DOUBLE, |_caller, n, decision| {
        Ok(decision.fulfill(n.saturating_mul(2)))
    })?;
    Ok(router)
}

pub fn limit_input() -> std::io::Result<()> {
    layer::wrap_method(DOUBLE, 0, |_caller, n, next, _context, _decision| {
        if n > 100 { next.call(100) } else { next.original() }
    })
}
# }
```

Run `provider()?.publish()?` in a worker, or return that router from the embedding host's `SessionInterfaces::register_builtin` factory. Use `add_with_context` for scoped helpers and logging. The router derives its descriptor from registered methods and rejects mismatched versions or duplicates before publication.

A layer can inspect `next.original()?.value()`. Return the original `Response` to relay the exact bytes, including fields added in later minor versions, and the downstream decision. `next.call(input)` replaces the input. Use `Response::new(output)` and settle the decision when replacing a reply. A multi-operation layer can call `layer::handle_method` from `wrap_with_context`. Forwarding keeps the original caller and operation. An independent call uses the layer's own identity and grants. A recursive call into an occupied endpoint returns `Busy`.

### Compose plugins

A hook owner defines the wire types and a stable versioned name. The operator supplies the ordered list of participant methods. `broadcast` gives every participant the same input. On `Hook<T, T>`, `chain` sends the latest successful JSON value to the next method. Examine each `Answer::reply` for dispatch errors, provider decisions and audit IDs. `Answer::value` returns only a decoded, confirmed contribution. The broker checks JSON syntax and sizes. Owners and participants must validate their domain schema before applying changes.

```rust
# #[cfg(feature = "interfaces")]
# mod example {
use vibeshine_sdk::interfaces::{InterfaceError, Services, extensions::{Cursor, Hook, Topic}};

const SCALE: Hook<u32, u32> = Hook::new("example.scale.v1");
const LEVELS: Topic<u32> = Topic::new("example.level.v1");

fn poll(services: &dyn Services, cursor: &mut Cursor) -> Result<Option<u32>, InterfaceError> {
    let Some(delivery) = LEVELS.next(services, cursor)? else { return Ok(None) };
    let replies = SCALE.chain(services, &delivery.event.payload)?;
    Ok(replies.iter().rev().find_map(|r| r.value().copied()))
}
# }
```

Use `SCALE.method("example.math", 1, 0, "double")` to declare a matching participant. Each invocation requires the hook grant and all participant grants. Up to eight methods share one deadline. Each contribution is limited to 2,048 serialized bytes. Failed or oversized results leave the previous input in place. A JSON value can still be incompatible with the next typed method.

`Topic::publish` returns the broker's sequence number. `latest` reads the newest event. For ordered delivery, use a separate `Cursor::default()` per topic and registry, or resume with `Cursor::after(sequence)`. `Delivery::missed` counts evicted records. A schema error advances past that record. Publishers and readers need separate grants. The broker supplies the publisher identity and retains up to 64 events of 8,192 bytes each in memory. A registry can span multiple PLAY attempts, so include the generation in a session-specific payload.

## Propose settings for an authorized stream

Build [session_processing](examples/session_processing.rs) with `cargo build --locked --features worker --example session_processing`. The [v2 manifest](examples/session_processing.manifest.json) requests four optional User operations. The [operator graph](examples/session_processing.json) applies to app 42 and limits gamepad changes to local slot zero.

Use `session::worker::add_plan` with a method from `session::processing`. Register just the hooks you need on a single `Router`, then call `publish()`. The callback receives `StreamInfo`, provider context and the decision. Return `decision.fulfill(Ok(Some(plan)))` to contribute or `decision.fulfill(Ok(None))` to abstain. Constructors and JSON decoding enforce the same limits.

* `AUDIO_PLAN` accepts `AudioPlan::new(left, right)` in percent from 0 to 100 before Opus encoding.
* `INPUT_PLAN` accepts `InputPlan::new(percent)` from 1 to 200 for relative motion.
* `GAMEPAD_PLAN` accepts `GamepadPlan::new(slots, deadzone, rumble, haptics)`. Use a nonzero bit mask for local slots 0 through 15. The maximum deadzone is 32767. Feedback limits are percentages up to 100.
* `LAUNCH_PLAN` accepts `LaunchPlan::for_stream(stream, keep_visible, disable_renderer_vsync)` for a fresh direct game launch. The host preserves explicit settings.

Plans carry no raw media, events, handles or arbitrary launch options. The host checks each operation separately and stops using live settings on grant loss. Already queued media and running processes can retain prior effects. Existing `StreamPlan` workers need no changes.

## Propose a frame effect

Build [frame_plan](examples/frame_plan.rs) with the `worker` feature, use its [signed User request](examples/frame_plan.manifest.json) and give the operator the matching [session graph](examples/frame_plan.json). The `session::worker::publish_frame_plan` callback receives negotiated stream information once per PLAY. Return a validated `session::ColorMatrix` with `decision.fulfill(Ok(matrix))`. Each row contains red, green, blue and bias in thousandths. Nonnegative values must sum to at most 1000 per row. The example blends halfway to red. It requires no access to pixels, storage or a device.

The host selects at most one plan and owns execution, timing and fallback. Treat this as an optional cosmetic change. Unsupported surfaces and HDR can keep the original picture. Existing `StreamPlan` publishers need no changes. A plan grant cannot authorize receiving frames.

For experiments with custom GPU code, Linux `frame_processor::serve` requires a separate signed User `process` grant. Protocol v1 accepts one pair of disposable linear XRGB8888 sRGB DMA-BUFs at the approved size. The host checks the acquire fences. Return a native completion fence covering the last input read and output write. The host retires unusable sessions. Never export a shared capture pool to this protocol.

## Provide a video encoder

Linux playback workers run `encoder::worker::publish` with an `EncoderProvider`. Require `vibeshine.worker/1` operation `encoder` in a signed User v2 package. Playback approval is separate from diagnostic approval. The host can reuse a compatible worker from discovery through the matching probe and open for a single PLAY. Release probe resources before open. Keep each session independent and expect a new worker for a different configuration or later PLAY.

Implement `encoder::EncoderProvider` to register candidate IDs, supported codecs and input kinds. The host resolves provider and backend preferences. A candidate is usable for a request when its `probe` confirms that the requested configuration and device can produce valid coded output. Release the probe's resources before returning. The host opens the selected candidate with the same `EncoderConfig` on its video layer thread. Use the scoped `ProviderContext` to register releases during open and to log failures and feature degradation.

An `encoder::EncoderSession` accepts owned frames. `Busy` returns the unaccepted frame to its caller. A provider can accept a frame before output is ready and subsequently return exactly one access unit from `poll` or `drain` with the source sequence and timestamp. Do not silently discard an accepted frame; report an error if the session cannot produce its output. `DrainResult::Complete` means every accepted frame's output has been returned. `output_due` reports whether the provider expects to return output without another accepted input; return `false` while a valid lookahead tail needs more frames. Its default is `false` for compatibility, so immediate-output providers should opt in. The Vibeshine host currently allows at most 256 outstanding accepted frames and interrupts an encoder instance after two seconds without output once output is due, the host queue is full, or drain is active. Timeouts leave the route unverified. An error obtaining an optional readiness hint disables the hint for that instance while normal polling continues. Retain every accepted input or equivalent importer lease through its final encoder read. In particular, synchronize native acquire fences or keyed mutexes before reading. Release imports promptly after that read so capture can present again. `drain` closes submission intake and exposes any outstanding output. Retirement calls `cleanup` on the owning thread.

Implement `EncoderSession::control_reported` when applying a control can degrade a feature or use a fallback. `Applied` can carry the reason and effect of a change, while `Unsupported` and `Reopen` require an explanation. The default adapts existing `control` implementations. Isolated encoder protocol 1.4 lets the host request the full outcome and also accepts the original control request format.

The host can request live RTX HDR processing changes with `EncoderControl::SetRtxHdr`. The trusted session supplies effective settings for the captured application. Apply the update without changing the negotiated output format, request `Reopen` if it requires a new encoder instance, or report `Unsupported` with a scoped warning. An isolated encoder uses version 2 of the worker transport with SDK 0.3. Its `vibeshine.encoder` interface descriptor remains on major version 1. Minor version 1 adds live RTX HDR control, minor version 2 adds calibrated gamma LUT transport, and minor version 3 adds the output-due hint to the existing poll exchange. The host uses capacity and drain bounds for workers advertising a lower minor version without the hint.

An encoder can fail its own operation when a default would violate the negotiated codec, color or another requirement. Include that requirement in `EncoderError` and log the local outcome before returning. Preserve any existing audit ID. The host evaluates viable routes, retries the configuration where appropriate and owns any stream decision. [Encoder provider contract](src/encoder.rs)

## Operation outcomes in SDK 0.3

Providers, stream hooks, observers and one-shot workers receive a pending `outcome::Decision`. Mark it fulfilled at the point where the requested work completes, including ordinary idle or backpressure results. When a feature is skipped, degraded or handed back, construct the explanation at the decision and retain the ordinary typed result. The SDK submits the warning and carries its contents with the result even if diagnostic delivery fails.

```rust
use vibeshine_sdk::{logging::{FailureAction, Logger, Warning}, outcome::Decision};

fn select_display(requested_available: bool, logger: &Logger, decision: &mut Decision) -> bool {
    if requested_available {
        *decision = Decision::fulfilled();
        true
    } else {
        *decision = Decision::explained(logger, Warning::new(
            "Requested display unavailable", "The selected connector is disconnected",
            "The host can select another display allowed by this request.",
        ).for_operation("display.select", FailureAction::UseFallback));
        false
    }
}
```

A wrapper forwarding the same outcome inherits the downstream decision. A wrapper changing the user-visible outcome supplies its own. A plugin-defined payload can describe an opaque result. The host validates its disposition and checks independent evidence wherever its adapter understands the result.

Rebuild signed providers, layers and one-shot workers against this SDK. The new host requires version 2 worker communication. Use `Worker::run_with_context` for the full lifetime of a state worker or consumer. Returning a successful process exit code alone leaves the request unanswered.

Enable `lifecycle-tests` as a dev dependency and call `outcome::contract::verify` from a test that drives your real provider or wrapper. Return what the adapter observed and whether it issued an outcome diagnostic. The contract exercises success, idle, explained fallback, failure, an unanswered operation, a fallback missing its explanation, a contradiction and recovery. Use `verify_with_invalid_effects` when the adapter has independent evidence that allows it to retain the original output while reporting a violation. Run these tests with `cargo test` in the plugin checkout. A plugin's private build and test results are independent of host runtime validation.

## Provider helpers and cleanup

Reserve shared resources before touching them, including during partial setup. Call `ctx.reserve(ResourceReuse::AfterRelease(key))?` with a stable resource identity shared by all conflicting in-process routes. The host holds a scope claim through helpers, registered releases and backend destruction. Failed release leaves the key fenced. Instance-owned resources use the default `Independent` condition. Use `Shared(key)` for compatible owners that must still respect an exclusive claim. An encoder can return its declaration from `EncoderProvider::resource_reuse` so the host can check both probe and open. Existing driver or kernel arbitration still applies.

A signed worker with process-scoped exclusive resources declares `"reuse":"after_process_exit"` in its signed manifest. The host releases that claim after observing process exit. A claim in a worker's address space covers that process only. Interface wrappers can initialize with `interfaces::worker::layer::wrap_with_context`. One-shot consumers can use `Worker::run_with_context` to report their operation result before local cleanup.

Add the SDK feature `lifecycle-tests` to your dev-dependencies. Run `lifecycle::contract::verify` with a fixture wired into your real factory, operation, and cleanup supervisor. Use `verify_attempts` for transport-specific fixtures, checking typed replies, deadline, diagnostics and release at the transport boundary. Both exercise the same scenarios and a subsequent healthy attempt. [Test harness](src/lifecycle/contract.rs)

Use `fixture.prepare_with_cleanup_hook(&context)` when testing a provider, and
call `fixture.cleanup()` from its cleanup method. The harness checks that a
wrapper forwards cleanup exactly once. Use `fixture.prepare(&context)` for
resources released by registered scope callbacks, including wrapper-owned
resources. Both forms cover partial setup, cleanup errors and panics, and stalled
cleanup after success or failure; they verify the original result, bounded host
wait, resource fence, independent recovery and structured warnings.

A layer factory receives a `lifecycle::ProviderContext`. Signed interface providers receive the same capability through `interfaces::worker::publish_with_context`. Keep ordinary operations on the layer thread. Register each acquired resource's release with `defer_cleanup`. An optional helper receives owned jobs and a cancellation token. This example keeps a two-item mailbox for independent work.

```rust
use std::num::NonZeroUsize;
use vibeshine_sdk::lifecycle::{Cancellation, Helper, ProviderContext};

fn start_helper<T: Send + 'static>(
    ctx: &ProviderContext,
    process: impl FnMut(T, &Cancellation) + Send + 'static,
) -> std::io::Result<Helper<T>> {
    ctx.spawn_helper(NonZeroUsize::new(2).unwrap(), process)
}
```

Use `helper.try_send(job)`. A full or closed mailbox returns the job to its caller. On provider stop, queued helper work expires and running work must check cancellation around bounded waits. Use owned data or instance-specific handles for late work. On its layer thread the host joins helpers, calls the provider's `cleanup` hook and unwinds deferred release steps in reverse order. Registered steps also run after partial initialization. Return a `CleanupFailure` with a log-safe reason and any original audit ID. Cleanup errors, panics and expired deadlines produce warnings. Stream startup, replacement and closure can proceed.

## Plugin settings layouts

With `json`, `Schema::from_fields` creates a validated form with one console editor per field, in order. Use one `Reader::snapshot` per operation so all settings come from the same revision.

```rust
# #[cfg(feature = "json")]
# {
use vibeshine_sdk::settings::{Field, FieldKind, Schema};

let schema = Schema::from_fields("Controller profile", [
    Field::integer("rumble_percent", "Rumble (%)", 70, 0..=100)
        .with_description("Applies on the next launch or resume."),
    Field::new("invert_right_y", "Invert right stick Y", FieldKind::Boolean { default: false }),
]).unwrap();
assert_eq!(schema.components.len(), 2);
assert_eq!(schema.effective_values(&Default::default()).unwrap()["rumble_percent"], 70);
# }
```

On Linux and Windows, a signed provider can call `settings::worker::register(schema)` during initialization and `settings::worker::reader().snapshot()?.decode::<MySettings>()` on a later request. The [controller worker](examples/session_hooks.rs) reads the form directly into a `StreamPlan` for each new PLAY.

Declare each field's type, default and constraints with `settings::Schema`. To arrange those fields using Vue single-file syntax, compile a settings template during packaging and supply the resulting component array in the schema. The host validates the field bindings and renders the console controls. [Vue settings authoring](tools/settings-vue/README.md)

## Persistent module state

Use `state::StateStore` to get, put, delete or list records under a module’s own identity. An empty prefix lists all its keys. Use `apply` with expected values and a batch of changes for atomic updates. The default API uses bytes and has no dependencies. Enable the `json` feature for typed JSON methods or `worker` for the native state channel. The module owns its record schemas.

`JsonState::update_json(key, retries, transform)` checks the exact previous bytes when committing the transformed value. Only a confirmed conflict retries the read and transform. Keep the transform free of side effects. Other failures, including a lost write acknowledgement, return immediately.

A one-shot signed worker calls `WorkerState::stdio()` to obtain the store that the host assigned to its process. All handles share the same request channel. The host binds ownership to the pinned publisher key and signed module ID, so an update under the same identity can read previous records. Enable the `worker` feature to build the [launch counter example](examples/state_worker.rs).

Use `state::ProtectedStateStore` for credentials. The operator grants it separately to a module. A native worker uses the same `WorkerState::stdio()` handle. Call `get_secret(key)` to read a value and `compare_exchange_secret(key, expected, replacement)` to create, rotate, or delete it. Use `None` for an absent value. A missing grant returns `StateError::Unavailable`. The host selects the module namespace and enforces administrator-only data-file access.

## Application frame limiting

Use `frame_limiter::FrameLimiter` to supply child launch environment edits for
an authorized application and a typed `FrameRate`. The host checks the provider
decision and applies the plan to the child command. Providers report a failed or
degraded contribution through the Logging SDK. An unavailable contribution
leaves application admission with the host. Child-only effects follow the
application process lifetime, including across a transport pause.


## Report plugin stages

Call `vibeshine_sdk::trace::stage("device.wait")` to record an internal
milestone in a provider call. Use a static label with at most 64 ASCII letters,
digits, dots, underscores, or dashes. Keep values such as paths, endpoint
addresses, input events and credentials out of stage labels. Stage reports are
best effort. Older hosts and applications without a collector can still load
the worker and use the same plugin interfaces.

A trusted host can register an in-process hook with `Hooks::push_named` to show
the selected plugin identity beside that hook. Its continuation retains the
operation context and can be invoked once. Use the Logging SDK for warnings
that carry the reason and user-visible effect of a degraded operation.
