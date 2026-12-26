# Linked launch targets

A launch target is a capability of one already running, paired host. The provider names the capability and decides when to offer it. The host still owns the session. A client module chooses local actions for compatible advertisements. Existing plugins can omit every addition here.

## Add a review action

The [host module](examples/render/host.rs) and [client module](examples/render/client.rs) compile in the two SDK test suites. They let a reviewer choose **Review the mix** for an application. The host observes audio packets through the existing stream filter. Each provider file needs only its own SDK as a direct dependency. The two modules use the same contract.

| Field | Example | Purpose |
| --- | --- | --- |
| provider and feature | `studio` and `review` | Identify the linked provider and its feature |
| client | `core.review` | Match a locally installed module |
| namespace and version | `review` and `2` | Select the wire contract |
| resolved key | `mix` | Identify the available target on this host |

1. Export a `session::LaunchTarget`. Its only callback returns the current key or `None`. Keep it fast, side-effect free and safe to repeat. For example, return `None` while the mixer is disconnected. A panic or invalid result withdraws the offer. Identifiers accept 1–64 lowercase ASCII letters, digits, periods, underscores and hyphens, excluding `.` and `..`. Versions start at 1.
2. Have the distributor link the module and approve the target. A minimal Amaterasu registration for the example uses the existing passive hook and the new target.

   ```rust
   let pairing = pairing
       .with_stream_hooks(review::Review)
       .with_launch_target(review::TARGET)?;
   ```

   On Windows, a studio requiring verified capture can replace the filter registration with `.with_stream_provider(review::Review, review::CLAIMS, &[])?`. Use one registration for the filter. Stream hooks apply to the configured host's streams. They are independent of target selection. The distributor enforces resource policy before starting a stream.

3. Export a `tsuki_sdk::actions::Describe` callback as in the client example. Check the supplied `Feature` with `matches` and return a local `Menu`. Missing settings mean configuration could not be loaded. Suppress execution in that case. The Tsuki distribution registers the tuple `(module_descriptor, review::DESCRIBE)` in its linked `ACTIONS` inventory with module ID `core.review`. The example uses a typed function pointer so Rust infers the settings type. The examples require no launcher pages, custom wire handlers or application imports.
4. Use a stable action ID and optional preference key. The launcher binds a saved choice to the source host, client module, preference key, action and destination. If the key is withdrawn or changes, the user must choose again or clear it. An explicit action can remain available. The review example offers an explicit action and a saved default. At most one action per menu can be primary, and it must target the same host. For another separately paired host on the same IP, supply a locally configured port and the required destination key. Such actions require selection or a saved preference. Set `focused` only when local audio and foreground input are required.

## What happens on Play

Paired discovery advertises a bounded `VibeshinePlugins` version 1 envelope. Each feature has its own contract version. The launcher accepts labels, ports and actions from linked local code only. It rechecks the selected library, destination identity, settings and capabilities before issuing a request. Cross-library launches require a unique stable catalog key in both libraries and matching application metadata. A missing or ambiguous UUID makes an ordinary game ineligible for cross-library dispatch. The built-in desktop has a distinct reserved key.

For the review example the trusted transport derives `/review-v2/mix/launch` or `/review-v2/mix/resume`. The provider never receives a socket, credentials or a command to execute. The host validates pairing, permissions, app selection and reservation ownership. It checks availability again after preflight and at PLAY. Resuming requires the same paused app, target and owner. A withdrawn, conflicting or mismatched selection fails without retrying ordinary Play. Older peers can still use the ordinary unversioned endpoints. A peer that omits stable keys cannot participate in cross-library dispatch.

## Optional resource and lifetime rules

- Ordinary `StreamHooks` filter events. A filter runs too late to prevent a default controller from being created. An approved `Resources::exclusive_controller` claim reserves that role before attachment. A duplicate claim fails registration. Live stream permissions still govern input. Reconnect creates fresh hooks.
- `verified_audio_capture` requests desktop checks independently of controller replacement. The Windows adapter checks the active console role or verifies the remote endpoint’s session assignment before reading each packet. A desktop change revokes that capture. It confers no speaker mute or playback isolation guarantee. A capture-only provider cannot promise silence on the physical host.
- Windows platform adapters may pass a `session::Workload` to a managed-app observer. Read `generation()`, then check `owns(generation, pid, creation_stamp)` before attributing a process sample. Discard stale samples on pause or generation change. Stop on provider cancellation. The adapter retains the job and process handles. An external handoff or scheduled launcher worker gives no evidence of managed game ownership.
- Use the existing `ProviderContext` for cancellation and diagnostics. A target makes no network grants. Keep platform-specific device, display, launcher and pacing policies inside the linked provider or trusted adapter.

## Check the examples

Run these from the SDK root with dependencies already cached.

```sh
cargo test --offline --locked --manifest-path host/Cargo.toml --lib --test launch
cargo test --offline --locked --manifest-path client/Cargo.toml --lib --test launch
```

The consumer contract tests also include the example sources directly. They exercise registration, paired discovery, reservation, audio filtering and authenticated launch and resume paths. They do not exercise physical devices or Windows desktop creation.
