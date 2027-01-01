# In-stream controls and observations

`viewer/1` is a local request and reply format on [session-hooks/1](../client/include/session_hooks.h).
Its selection, polling and result callbacks are the same in an isolated worker and a trusted package.
It does not create a route to a PC or disclose a peer's image, storage, native functions or device.
See [the standalone examples](../client/examples/viewer/README.md) for independent packages.

## Trusted launcher controls

During playback with a participating launcher, press **Ctrl+Alt+Shift+I** or
**Start+Back+X** on the primary controller. The latter uses the physical SDL
snapshot while the viewer has focus and no menu is focused. Release the buttons
before choosing a command. These gestures open a launcher window. A second
prompt asks for confirmation of the specific change.

* **Press Guide** sends one 300 ms press to player one. **Gamepad mouse mode**
  changes the current session, independently of the hold-Start shortcut. Both
  require the same attached controller with buttons released when focus
  returns. The request expires after two seconds. A snapshot mapper cannot
  generate a Guide press or supply the physical gesture.
  In this mouse mode either stick moves the cursor, A, X and B click left,
  middle and right, the bumpers use the two side buttons and the D-pad
  scrolls. Other players remain gamepads. Focus loss releases clicks.
  Choose mouse mode again to return to gamepad input.
* **Variable refresh rate**, **V-Sync** and **Bitrate** change one setting
  for the active game and reconnect to it. The launcher checks the effective
  launch arguments and rechecks the reviewed profile before saving.
  **Automatic** keeps bitrate selection with the launcher. Manual steps
  are 0.5 Mbps for standard video and 5 Mbps for PyroWave.
* **Connected controllers** shows visible players and local power status
  when the SDL broker is active. Choose **Identify** to request a single
  short vibration. Choose **Share this stream** to share supported touch,
  motion and power readings with the named provider while focused. **Stop
  sharing** withdraws that choice. The launcher confirms each action,
  including on identical controllers. A replacement never inherits the old
  controller's choice. Persistent grants are managed in the saved profile.
* **Live settings** come from the running providers' published keys. The
  launcher displays the provider, key and old and new values for review.
  Only bounded integers, booleans and choices are supported. A missing,
  replaced or stale row cannot authorize a save. The same live callback
  and revision checks apply as for an approved edit from a menu.

The launcher and viewer negotiate these controls on their private pipe.
The launcher gets a bounded list and can return a row and a value index.
Playback retains the actual instance and revision. A selection cannot approve
a session hook's request. Workers receive no extra fields, controller data,
launcher inputs or access to the host display. Older launchers continue to
use the existing hook protocol.

## Request only the operations you use

Select both `core.session-hooks.<suffix>` and `core.client-protocol.<suffix>` for this playback.
The protocol's `extensions.transport` declares the request scope. A different suffix gets none of
these privileges. The transport aggregate cannot lend them to another hook. For example, a
statistics overlay could use the following projection.

```json
{
  "extensions": {
    "transport": {
      "samples": true, "poll_ms": 50,
      "viewer": ["visibility.read", "metrics.audio", "metrics.pacing"]
    }
  }
}
```

The first snapshot starts the playback grant. On Linux and Windows a live, private
sandbox worker can receive it automatically for visibility, stream information,
controller activity, audio and pacing metrics, video
samples, monochrome, CPU frame roles, audio samples, levels, mixing and equalization.
Declare only the features you use. Reading, replacing, transforming and generating
frames remain distinct. A write-only worker receives no original pixels.

Automatic playback requires a poll interval of at least 10 ms and no additional
capabilities, channels, settings fields, menu surface, units or H.264 level override.
Permission grants are decided only when a plugin is installed or updated:
the launcher validates each grant against the hook's declared scopes and
worker image digest and allows it without asking again, including setting
changes and data transfers. Revocation stops access for that activation.
Only non-permission actions (reconnect, local disconnect and remote end,
controller adjustments, horizon and menu activations) require a separate
host confirmation. A manifest declaration or another plugin's
message cannot authorize an effect. A caller with previous read access can intentionally forward
what it learned through any independently authorized outgoing channel. Avoid granting both
capabilities where that disclosure would be unacceptable.

## Combined permissions

Combinations are part of the declared plan decided at install or update.
Only negotiated messages belonging to that hook count. A connected request
with a variable path, query, header or body also counts as a way to send data
to the paired host.

* Sending plus access to selected plugin settings, or sending plus compressed
  video units, does not ask again during playback; the combination is part of
  the installed plugin's declared grants. Independently granted timing samples
  can continue. A local recorder without a sender needs no extra prompt.
* Sending navigation events or shared labels, incoming messages combined with
  label publication, and publishing labels while reading settings are all
  decided at install or update, not during playback.
* Private decoded video, audio and controller hooks still cannot declare
  transport channels or call connected routes. Private observations cannot be
  combined with publishing menu or surface labels.

## Requests

A hook returns `STREAMING_HOOK_VIEWER` from `poll`, sets `message = 0`, chooses a correlation
`tag` and writes a single UTF-8 JSON object of up to 1024 bytes. Set one positive poll interval
of at least 10 ms. Copy replies before `result` returns. A negative decision, absent grant,
invalid object, stale value, conflict, busy reviewer or disconnected launcher yields
`accepted = 0`. A terminating process can disappear before a receipt is delivered. Never infer
success from a missing receipt or retry a destructive action automatically. At most one review
can be outstanding across the playback child. Other hooks keep running. Review times out at
30 seconds and sensitive actions from one hook are spaced by at least two seconds.

| Request | Required scope | Result |
| --- | --- | --- |
| `{"op":"snapshot"}` | One or more snapshot scopes, including `audio.mix` | Version 1 plus only the approved fields below |
| `{"op":"controller","deadzone":10,"rumble":40}` | `controller.deadzone` for deadzone, `feedback.attenuate` for rumble | `accepted: true` after the launcher confirms the exact limits |
| `{"op":"trim","speaker_mask":63,"gains":[50,50,100,40,60,60]}` | `audio.mix` | Apply local speaker trims to exactly this layout after access approval |
| `{"op":"mix","gain":50,"balance":0,"mono":false,"ceiling":12000}` | `audio.mix` | Install a playback-local instruction after access approval. Returns `accepted: true` |
| `{"op":"contribute","id":"dot","label":"Toggle dot"}` | `ui.menu.contribute` | Replace this hook's entire list with one row, returning `published: true` |
| `{"op":"contributions","items":[["dot","Toggle dot"],["reset","Reset position"]]}` | `ui.menu.contribute` | Replace this hook's list atomically with one to four distinct ID and label pairs |
| `{"op":"withdraw"}` | `ui.menu.contribute` | Remove this hook's rows and invalidate outstanding selections |
| `{"op":"activate","revision":"…"}` | `ui.menu.read`, `ui.menu.activate` | After confirmation, `queued: true` for one private selection |
| `{"op":"visibility","revision":4,"visible":true}` | `visibility.read`, `visibility.change` | New snapshot. Refetch after a stale revision |
| `{"op":"set","handle":1,"revision":"…","value":175}` | `fields.read`, `fields.change` | `saved` and `confirmed_live` booleans |
| `{"op":"settings","patch":{"video":{"stats":true}}}` | `stream.settings` | Save the game profile. Graph visibility also changes immediately |
| `{"op":"reconnect","patch":{"video":{"kbps":23500}}}` | `stream.settings`, `stream.reconnect` | Save, disconnect, revalidate the game and attempt resume |
| `{"op":"rate","kbps":20000}` | `stream.settings`, `stream.reconnect` and an approved transport range | Confirm and save a lower ceiling, then reconnect to renegotiate |
| `{"op":"horizon","horizon_us":12000}` | `stream.horizon` plus a current local confirmation | Change this playback's queue horizon inside its approved pacing range |
| `{"op":"disconnect"}` | `stream.disconnect` | Leave locally. The remote game can keep running |
| `{"op":"end"}` | `stream.end` | Leave locally and ask the paired host to end the selected game |

A successful stream-action receipt acknowledges the accepted local command. The launcher
owns subsequent connection and remote failures. It refreshes the authenticated library and
checks the endpoint, PC identity, current game and the resumed run stamp when available.
There is no process identity guarantee on servers that expose only a game ID. Service launches,
custom invocations and contexts without a verified game cannot provide ordinary game follow-ups.
The private launcher pipe uses a per-child nonce, one current ticket and a second commit after
approval for stream actions. A closing launcher revokes outstanding review. Bare playback without
an installed trusted reviewer cannot approve `viewer/1`. Existing ordinary local shortcuts
continue to work.

`stream.horizon` is an optional active-playback control. The launcher confirmation shows the proposed value and
the min/max range from the attempt's approved pacing proposal. The runtime rejects missing ranges, values outside
that range, undeclared grants, stale hooks and denied or revoked confirmations. Playback reads the selected value
from an atomic session-local control; it performs no file, network or launcher I/O. The setting is not saved to a
profile and disappears with the playback. Bitrate is fixed during stream negotiation, so changing it uses the
existing reconnect flow. The rate proposal requires an explicit current bitrate, a lower value inside
every approved transport interval and a step of 500 kbps (5000 for PyroWave). The launcher receives only
a video bitrate patch. The next negotiation can select a lower actual rate.

## Request monochrome playback

Declare `video.monochrome` and request snapshot access. After the grant, send
`{"op":"monochrome","enabled":true}` to neutralize the chroma planes of complete
8-bit or 10-bit frames before local overlays. Use `false` to withdraw this
hook's request. Other approved hooks retain their own choices. This grant
does not return any pixels. It can disable direct presentation while active.

## Observe decoded game video

Request `video.samples` on a matching private hook and poll `snapshot`. The grant covers potentially private video during this playback. Full-frame access requires a separate frame grant. The first approved request creates a fresh slot. Each subsequent
snapshot consumes at most one `picture`, omitted when no fresh sample is available.
The latest sample replaces the last one and expires after one second. Worker
retirement, launcher withdrawal or a new activation ends access.

A picture contains `sequence`, `width` (64), `height` (36), `bits` (8 or 10),
`hdr` and `yuv`. The last field is a row-major JSON array of 2,304 interleaved Y,
U, V triples at the original code depth, sampled at cell centers. The viewer
takes up to 20 samples per second before local filters and overlays. It skips
busy readers and only samples complete CPU planar frames. On Windows, an
approved observer makes the decoder use its CPU output path where supported.
This can add a copy during hardware decoding. The worker receives no GPU
handle. Direct presentation becomes eligible again when the last observer
leaves and no other feature requires pixels. A plugin needing
every CPU frame can use the separately selected `video-filter/1` role instead.

## Read, replace, transform or generate frames

Use `video.frame.read` for full decoded pixels or `video.frame.write` for blind
replacement. The `video.frame.transform` grant combines reading with submitting
a transform. Use `video.frame.generate` to supply an extra picture without
reading incoming pixels. Request read separately for input-dependent generation. These grants use the same matching private hook and install-time decision as
other local device scopes. No scope implies another.

The request vocabulary is `{"op":"frameinfo"}`, `{"op":"frameread","sequence":N,"offset":O,"length":L}`
and `{"op":"framewrite","sequence":N,"kind":"write|transform|generate","offset":O,"data":[…],"repeat":R,"commit":B}`.
After the initial approved `snapshot`, frame info returns `version`, `sequence`,
`size`, `width`, `height`, `bits`, `full` and `hdr`. The broker samples at most
20 times per second per format. A pin expires one second after capture. Frames
contain tightly packed Y, U and V planes. With `full` false each chroma dimension
is halved and rounded up. Ten-bit samples use little-endian 16-bit words. A successful read returns its requested `data` bytes;
a successful write returns `accepted: true`. Reads and chunked writes must
name that exact sequence and format and operate on its pinned copy, even if newer frames
arrive. Sequence numbers must increase. A frame is limited to 16 MiB and each read to
16,384 bytes; writes must be contiguous, and commit succeeds only when the full frame is
assembled. `data` is a repeated byte pattern (`repeat` must be positive); each pattern is
limited to 192 bytes so the JSON request stays within the 1,024-byte wire limit. Checked
expansion can reach 16 MiB, but the broker rejects any chunk or assembled output that exceeds
the announced frame size. Each submission targets the next eligible presentation,
not a paused source frame. Only one result can be pending. It expires after
100 ms and is consumed at most once with a matching format and active approval.
Generation can use a free midpoint slot when no other layer or linked proposal
has scheduled one. Late results can be dropped. Plugins cannot choose output dimensions. These operations do not grant a
GPU or decoder handle.

For large transfers, a hook may use the binary `FRM1` request form. Its fixed 22-byte
little-endian header contains ASCII `FRM1`, one-byte operation, one-byte flag, `u64`
sequence, `u32` offset, and `u32` length. Operation `0` reads `length` bytes and
requires flag `0` with no payload. It returns the raw bytes. Operations `1`, `2`, and
`3` write, transform, and generate respectively. Their payload must contain exactly
`length` bytes and the flag is the commit bit (`0` or `1`). Binary write requests
use one repetition of the payload. Length must be 1 through 1 MiB. The same frame
grant, approval, sequence, offset, and broker checks apply as for JSON requests.
The [Paint example](../client/examples/viewer/paint/paint.c) processes one
eight-bit image in chunks. Polling and copying add latency. This interface
does not promise per-frame processing at the display refresh rate.

Video and audio share four private media slots per playback, one per approved
hook. The isolated hook cannot share an overlay process, declare transport
message channels or use authenticated connected requests. See the
[Light meter example](../client/examples/viewer/README.md#light-meter).

## Process decoded game audio

The [Quiet and Center examples](../client/examples/viewer/README.md#quiet-and-center)
use two independent scopes. Neither follows from `metrics.audio`.
Each requires an active `session-hooks/1` binding and a matching protocol declaration.
Request a snapshot; declared grants apply. Hooks with local
device scopes use a private worker in isolated mode. They cannot join an overlay
worker, declare transport message channels or make authenticated connected requests.

* **`audio.samples`** exposes the most recent unmuted block of decoded GameStream
  audio before any mix. A snapshot consumes the pending block. If there is no fresh
  block, the `samples` key is absent. The value contains `sequence`, `channels`,
  `rate`, `speaker_mask` and `pcm`. The last field is a JSON array of interleaved
  signed 16-bit sample values, up to 256 complete frames and 2,048 sample values.
  Samples can include voices. No microphone or recording device is opened.
  Each reader has one private slot. New data replaces older data. Busy readers miss
  updates and blocks expire after one second. Use sequence gaps to detect missed data.
* **`audio.mix`** allows that hook to set a plan for later packets. Supply all four
  fields. `gain` is 0–100 percent. `balance` is −100 for left only through 100 for
  right only. `mono` averages stereo samples before gain and balance. Other layouts
  preserve their channel mapping and use only gain and ceiling. The absolute sample
  `ceiling` is 0–32,768. Values truncate toward zero. For identity use gain 100,
  balance 0, mono false and ceiling 32768. A mix-only hook receives no sample data.
  The optional `trim` instruction runs after this hook's mix, only on a matching
  16-bit speaker mask with the same channel count. Specify one even percentage
  from 0 through 100 per set bit, lowest bit first, up to eight speakers.
  Each new trim replaces that hook's previous trim. All 100s clear it.
  Resetting the mix and clearing the trim are independent operations.
* **`audio.levels`** adds the latest fresh decoded block's per-channel peak and
  integer RMS magnitudes to a snapshot. Each value is a signed-16 PCM magnitude
  from 0 through 32,768. The observation is bounded to eight channels and expires
  after one second and is consumed once. It runs before this viewer's processing
  instructions. Arrays contain one entry per active channel, in PCM order.
* **`audio.equalizer`** allows three fixed local bands and stereo crossfeed. Send
  `{"op":"equalizer","bass":100,"mid":100,"treble":100,"crossfeed":0}`
  to reset. Band values range from 0 (mute) through 100 (unity), so each band's
  contribution can only attenuate. Crossfeed ranges from 0 through 50 percent and
  trades that share from the current channel to the opposite stereo channel.
  Filtering runs before this hook's mix and trim and clamps output to signed-16 PCM.

Up to four approved hooks per playback can contribute. The viewer applies the current
instructions in approval order on its decoder thread. Observers always see the same
unmodified input. Both mapped GameStream audio and the legacy Linux stereo route run
this step before delivery to the selected output subprocess. A playback with no
approved hook keeps the borrowed PCM buffer. One or more active transforms share a
single reusable scratch buffer. The decoder performs no calls to plugins for this
step. Worker retirement, consent withdrawal or connection teardown removes that
hook's contribution. This bounded path does not support arbitrary per-packet DSP,
lossless observation, system volume changes or capture of another session.

## Cooperate on the menu surface

This is the worker equivalent of contributing a text element and receiving its action on
the named `menu` surface. Linked embedders retain their existing `ViewerHooks` API.
There is no dependency on a particular menu renderer. The toolkit and presentation stay
inside the renderer package. Each side starts with an approved `snapshot`.

* **Contributor.** Request `ui.menu.contribute` and poll every 10–500 ms. Publish each label
  using a local launch identifier. A label is 1–96 UTF-8 bytes, with no surrounding spaces.
  Use letters, numbers, spaces or the punctuation `-_.+!?,()`. Keep polling snapshots.
  The `published` flag becomes false after withdrawal or a two-second lapse. Publish
  again only when a new row is needed. Each publication replaces the previous one.
  Hooks that observe video samples, audio samples or controller activity cannot publish
  labels to other plugins. Use a separate contributor without private sample access.
  The eight-row limit is shared. Invalid or over-capacity batches leave the existing
  rows intact. A snapshot renews all your rows and delivers at most one action,
  oldest first. Replacing or withdrawing rows cancels their outstanding actions.
* **Action recipient.** Add `ui.menu.action` to receive an optional `menu_action` with
  your own local identifier on the next snapshot. Without it the row is informational.
  The event has no payload, caller-provided command or general dispatch path.
* **Renderer.** Request `ui.menu.read`. The `menu` array contains at most eight rows
  including `owner` and `label`. Render these strings as untrusted plain text. Missing
  contributors produce an empty array. Add `ui.menu.activate` to receive an opaque
  64-character `revision` when a row can be selected. Use only the token from your
  latest snapshot. An unchanged row can keep its revision between polls by that renderer.
  A two-second gap before making a selection requires a fresh snapshot. A successful
  activation invalidates every renderer's old token. Never infer authority from a label,
  a slot or a plugin's local ID.
* **Review and delivery.** Every activation asks the launcher to confirm one selection.
  It shows the actual requesting and receiving hooks, their image prefixes when available
  and the proposed label. A renderer can initiate a review without a genuine user gesture.
  Confirmation is the trusted decision. At most one event can wait per row for up to two
  seconds. The receipt acknowledges queuing only. Withdrawal, replacement, expiry, retirement
  of either hook or revocation discards pending work. A new playback starts empty.

Treat a menu label as a deliberate publication to every approved menu reader. A publisher can
encode information in its label. Do not approve publication by a confidential reader where
that disclosure is unacceptable. Selections grant no new access to streams, settings, input
or files. The recipient remains responsible for its own plugin-local behavior.

## Cooperate on a named surface

An SDK worker can use the same bounded contribution and selection flow on one named surface.
Set `viewer_surface` in its transport plan and request only `ui.surface.contribute` and
`ui.surface.action` for publishers, or `ui.surface.read` and `ui.surface.activate` for readers.
Names are lowercase identifiers of up to 64 characters and cannot be `menu`. A plan cannot mix
named-surface and legacy `ui.menu.*` grants. The selected name is fixed for that worker scope.

Snapshot readers receive their rows under `surfaces`, keyed by the selected name. Publishers
receive `published` and, when separately approved for actions, `surface_action`. Contribution,
renewal, replacement, expiry, aliases and activation checks are all limited to that partition.
The trusted launcher names the surface in both the access prompt and each selection prompt.
Named surfaces have separate eight-row capacities and do not expose or consume legacy menu rows.

## Consume snapshots

* `visibility.read` returns `visible` and a numeric `revision`. The menu, focused keyboard and
  primary controller shortcut share this playback-owned state. Do not keep a second visibility
  toggle or relay the controller shortcut from a peer.
* `stream.read` returns `profile` with requested `kbps`, `vsync` and `vrr` when known. Zero
  bitrate means automatic. No process arguments or PC address are present.
* `navigation.menu` has a separate, explicit entry in the access review. Use a 10–100 ms
  poll interval. Up to 16 approved hooks per playback receive independent `navigation`
  lists of up to eight ordered actions. A duplicate panel identity or a full table
  rejects the access request. On a focused client with no focused panel, player one's
  Start+Y sends `open` to all live subscribers. Only when its own topmost focused
  overlay has the same ID suffix
  and worker image can it receive `up`, `down`, `left`, `right`, `select` or `back`.
  These map to D-pad, A and B presses. Consumed buttons stay withheld through release.
  Focus loss clears the queue. After a 250 ms poll gap, pending actions expire and capture
  stops until the next poll. Revocation and teardown release the route. The disconnect
  and visibility chords remain host controls. Navigation cannot confirm a launcher prompt.
* For menus that request only semantic navigation, the trusted viewer can
  also offer to pause player one's game input during menu focus. It sends
  `protect_gamepad: true` in the launcher envelope outside the plugin's
  proposal. The launcher describes this behavior in its prompt and returns
  `allow-focus` only on approval. The receipt is separate from ordinary
  navigation. Older launchers can still answer `allow` to withhold only the
  buttons consumed by navigation. With focus protection active, pressing
  Start+Y again in the focused menu sends one `back` action. The viewer
  keeps all other controls local. The plugin receives no extra button data
  or grants. A menu that requests raw buttons or explicit capture keeps its
  declared behavior.
* For the same semantic menu, the viewer can offer shared navigation by
  also sending `shared_navigation: true`. A separate `allow-controllers`
  receipt authorizes Start+Y on any single controller. While that exact
  menu has focus, all controllers pause game input and can navigate with
  the D-pad, left stick, A or B. Vertical movement repeats after 400 ms
  and every 120 ms thereafter. The menu receives only actions, never an
  axis value, slot or device identity. Held buttons remain consumed until
  release. A hotplug or return to focus needs a fresh edge. A previous
  player-one approval cannot authorize shared navigation.
* The launcher's face button preference swaps Select and Back on every
  eligible controller. It leaves the physical Start+Y opener, release
  masks and separately approved raw button samples unchanged. Additional
  gameplay remapping stays with the gameplay report.
* Isolated `controller-source/1` providers that see `STREAMING_OPEN_ISOLATED`
  can pulse `STREAMING_PAD_REQUEST_MENU` in player one's `controllers()`
  result instead of synthesizing Start+Y. Release it between requests. The
  viewer strips this bit from every player. During focused playback with
  no panel open, a rising edge delivers `open` to a live, approved
  `navigation.menu` hook from the same image. The same edge can send
  `back` while that hook's menu has approved focus protection. Otherwise
  it is discarded.
  No approval information flows back to the controller. The request alone
  does not suppress any physical buttons or grant capture.
* On Windows and Linux, an isolated keyboard-only menu can pair with a
  controller source from the same active library and an unclaimed keyboard
  observer sharing its drawing role. The viewer reads the selected draw
  binding's `shortcut` setting. It recognizes `Start+Select+L1+R1`,
  `Start+Select`, `Hold Select` and `Hold Start`. Only the paired launcher
  can approve `allow-panel-keys` for the image, game and shortcut. Start+Y
  also opens the panel. A generated Ctrl+Alt+Shift+O goes directly to the
  observer. While the panel owns focus, game input pauses on all controllers
  and navigation goes to the panel as arrows, Enter and Escape. Reports from
  these notifications are discarded. No OS key event or pad data is sent.
* A companion `session-hooks/1` role disables keyboard translation. For
  controller sources declaring `sandbox_shortcut`, the primary source owns
  that shortcut on controller one. Only a live shared navigation approval
  and a separate `allow-panel-shortcut` decision can extend it to controllers
  2–16. Actions go to the existing hook. `Only Start+Y`, an unknown value,
  loss of focus, a stale hook or a replacement image disables this extension.
  Neither answer grants access to raw buttons.
* Some controllers translate the configured shortcut into a Start+Y pulse.
  The viewer compares it with the trusted primary attachment and buttons
  from that same poll. A matching translation becomes a local same-image
  request and cannot reach the game, even without approval. A physical
  Start+Y press still needs an approved menu to consume it. Replacing a
  controller clears its shortcut and repeat state.
* The bundled four-button disconnect remains available as a 1.5 second hold
  while an approved shortcut is active. Without approval the normal input
  policy applies. No shortcut is assembled from more than one controller.
* To recognize custom shortcuts, add `navigation.buttons` alongside `navigation.menu`.
  This requires explicit approval and works even while the menu is closed. Each
  `viewer/1` snapshot can include `"menu_buttons":[[34,0],[45,48],[59,0]]`.
  Each pair contains milliseconds since approval and player one's mapped button
  mask before menu suppression. Process up to 32 changes in order. A held level
  repeats with its latest sample time on polls without changes. Compare levels
  to detect edges. Clear shortcut state when the field is absent or empty.
  Only focused playback with no competing panel supplies samples. No other
  player, device identity or analog values are included. These hooks cannot
  declare channels or publish menu or surface contributions.
* To block gameplay during menu interaction, add `navigation.capture` alongside
  `navigation.menu`. The game receives neutral player-one reports, including
  sticks, triggers and touch releases, only while the matching panel owns focus.
  Button presses consumed while open stay suppressed until release. The menu
  keeps receiving its navigation actions. These two grants are independent.
  Recognition alone does not suppress a custom shortcut before a panel opens.
* `metrics.audio` and `metrics.pacing` add arrays `audio` and `pacing` of fresh observations.
  Each cursor is private to its hook. At most 32 records per series are retained for one second.
  Omitted arrays mean no new samples. Age out the last value. Keep drawing base arrival and
  presentation measurements without either optional provider.
* `fields.read` returns `fields` for active providers that explicitly publish the requested
  contract and key. Add `"viewer_fields":[{"contract":"video-filter/1","key":"brightness"}]`
  beside `viewer` in the transport declaration. Each row has a handle, contract, key, kind,
  current value, numeric bounds or choices and a 64-character opaque revision token. Use the
  exact current pair of handle and token. Do not match a plugin by filesystem path or guess
  among ambiguous rows. A refresh, new peer or changed field can invalidate old tokens.
  At most 16 requests and 16 published rows are allowed. Large optional choice lists can be
  omitted to preserve the two observation windows. The total reply limit is 128 KiB.

## Select an additional player

With an SDL snapshot mapper, request `controller.players` and obtain
snapshot access first. Submit `{"op":"player","player":2,"observe":true,"deadzone":10,"rumble":60}`
to request approval for player 2. Additional players are numbered 2–16.
Deadzone and rumble require their respective grants below. Omit either
field to preserve that limit. The assignment follows the logical slot
on hotplug. Use `{"op":"activity","player":2}` to consume its latest approved
sample or read the `players` pairs in a snapshot. A sample is consumed once.
Only the session's trusted input owner can route a physical effect.

## Adjust a focused controller

On Linux and Windows, a private `session-hooks/1` worker can participate
without taking over `controller-source/1`. The controls below affect only
the visible SDL controller assigned to player one while the viewer has
focus. The assignment may change on hotplug. They work with the stock
SDL input path or a snapshot mapper. Legacy plugin polling and the
XInput fallback have no such controller channel.

* `controller.activity` adds an optional `"controller":{"left":5,"right":50}`
  to an approved snapshot. These are stick magnitudes in 5% steps, measured
  before plugin mapping. The trusted device owner provides the latest
  sample once per reader. It drops unread data on focus loss and after
  250 ms. Absence means no current observation. Directions, button values,
  device identifiers, battery and sensors stay private.
* `controller.deadzone` permits a request to ignore deflection within
  0–25% of the radius of each stick after mapping. `feedback.attenuate`
  permits a request to scale new scalar rumble and trigger vibration
  to 0–100% of the original strength. Neither permits a read, starts
  an effect or changes its target, duration, priority or waveform.
* Send either or both integer fields. Each update needs a separate
  confirmation showing those exact percentages. Omitting a field keeps
  that hook's previous limit. Use 0 for deadzone or 100 for rumble to
  remove that limit. The largest radius and lowest rumble percentage
  among current hooks win. A receipt confirms registration. It says
  nothing about attached hardware or actual vibration.

The runtime supports at most 16 active controller hooks. The input
thread never waits for a peer. Retiring the hook, closing its launcher
session or revoking its activation disables further observations and
limits. Device scopes require a private hook without outgoing transport
channels. See the [Trim example](../client/examples/controllers/README.md#independent-stick-adjustment).

## Publish observations or editable settings

* **Audio output** may append `StreamingAudioOutputMetricsV2` to the existing V2 table, set
  `STREAMING_AUDIO_METRICS` and supply a nonblocking `metrics` callback. Return 1 only when
  an actual device request has been measured. Use the provider's queued duration separately
  from its target. See [provider_extensions.h](../client/include/provider_extensions.h).
  The metered IPC envelope adds 28 bytes to an existing report. Older clocks keep their
  38-byte report. A sample includes a sequence, queue, target, callback interval, requested
  duration and cumulative underrun and refusal counters.
* **Video pacing** may append `detail` to the sized [StreamingPacingV1](../client/include/pacing_provider.h)
  table. Report the submitted frame, RTP time, flags, measured queue, drawing time, buffer,
  lateness, lead, host jerk and signed timing adjustments. Use microseconds. Set
  `STREAMING_DETAIL_QUEUE` only for an available queue value. A worker attaches the last
  committed 64-byte record to the next ordinary planning reply. The final commit may have no
  following plan. These observations never control a presentation deadline.
* **Video filter, draw or a single selected pacing policy** may declare `"liveSettings":["key"]`
  as a subset of its ordinary boolean, integer and choice settings. Implement the optional
  `streaming_apply_setting_v1` export for draw and filter or the sized pacing `apply_setting`
  callback. The host resolves the exact open provider and rechecks its image, schema, grants,
  stored revision and typed value before saving through the existing settings store. A positive
  `confirmed_live` means the worker acknowledged that edit. Native and pacing callbacks can
  consume a pending edit on their next ordinary invocation. A false value means the edit was
  saved and live application remains unconfirmed. Cancellation discards an undelivered live
  update without undoing an approved save. A stopped, busy or unsupported provider may
  require the next stream. Stacked pacing policies cannot expose per-layer live fields.
* **Legacy isolated picture effects and timing policies** can publish through
  `tsuki_live_v1` when their standard live callback is absent. The
  [worker](../modules/client/legacy_settings.h) checks the table size, both accessors
  and the exact provider ID. It asks about the effective settings of the selected
  role at draw open or after configuring a single pacing policy. Each matching key and value
  sets one bit in a 32-bit reply. The viewer matches these positions to its own
  configuration. An explicit `liveSettings` list limits publication, including
  `[]` for none. An omitted list allows the table to publish the matching keys.
  The same viewer grants, requested keys, revisions and per-edit approvals apply.
  The worker checks the setter and reads the value back. Timing edits stay
  unconfirmed in the viewer because their delivery is queued for the next
  presenter call. This interface never loads a second provider or exposes one
  provider's functions to another. Use the declared list and standard callback
  for new providers.

Only the trusted application calls `ClientBridge::installViewerHost`. Keep confirmation and
profile persistence outside any plugin-controlled scene. The Rust and Qt [validators](../client/qt/streamsettings.h)
restrict changes to typed video settings, overlay, grayscale and VRR. A patch cannot contain
raw arguments, paths, a host, a device, authentication material or an arbitrary operation.

## Regression checks

Run `cargo test --manifest-path runtime/Cargo.toml --lib isolated_viewer_audio -- --ignored --test-threads=1 --nocapture`
with a C11 compiler and real SDK User isolation. The test uses the same compiled hooks
in both modes, in-memory Opus packets and simulated launcher decisions. It compares the
processed samples after device-side unpacking. Set `STREAMING_VIEWER_BENCH=1` for
local processing timings. Run the ordinary `viewer::pcm::tests` for slot bounds and
sample-access denial.

Use `isolated_pcm_device` with the same ignored-test options to include the mapped
output queue. The test runs in a temporary child, asserts SDL's disk audio driver
before opening the queue and compares 2,400 stereo frames from the recording in
each mode. A missing disk driver fails the check without opening a hardware device.

```sh
cargo test --manifest-path plugins/Cargo.toml --lib viewer::
cargo test --manifest-path runtime/Cargo.toml --lib viewer::
cargo test --manifest-path runtime/Cargo.toml --lib isolated_viewer_menu_and_meter_same_binary -- --ignored --test-threads=1
cargo test --manifest-path abi/Cargo.toml --no-default-features --features client-managers --lib native::pacing::
```

Build [viewer.pro](../client/qt/tests/viewer.pro) with Qt 6 in an empty build directory and run
`viewer` to exercise real launcher state changes against a deterministic local companion.
The isolated example regression needs Linux or Windows GNU SDK sandbox support and a
C11 compiler (`gcc` on Windows).
On a noninteractive Windows station, the SDL-free worker can deliver focused
desktop events directly to pure mappers. Private SDL event watchers and legacy
SDL controller mirrors still require the interactive dispatcher. No native
fallback occurs when a package needs an unavailable windowing DLL.
The same-binary regression closes both sides of a pending settings review in
separate runs and checks the
saved value before and after fresh approval. Set `STREAMING_VIEWER_BENCH=1` on
that test to compare 512 warm snapshots with and without six video and five audio
samples per poll. The reported poll cost includes both worker callbacks. Collection
time is reported separately. This is a synthetic burst on the control thread.
The optional `timestamp_pacing_live_matches_trusted` and
`isolated_audio_buffer_reports_real_callback_queue` tests execute explicitly trusted fixture
images locally and then through SDK workers. Use only locally reviewed packages for those
tests. Set `STREAMING_TEST_PACING_DIR` or `STREAMING_TEST_AUDIO_DIR` to the respective
`core-plugins` folder. The former needs a trusted stock `core-plugins/core.vrr.so` beside
the test executable. The latter requires `SDL_AUDIODRIVER=dummy`.

For the optional navigation migration, point `STREAMING_TEST_MENU_DIR` at the reviewed
Controllers package's `core-plugins` folder. Run `isolated_viewer_menu_navigation`
with `--ignored --test-threads=1` on Linux. For a software-only check, select
`SDL_VIDEODRIVER=offscreen LIBGL_ALWAYS_SOFTWARE=1`. This exercises a real isolated
hook and draw provider with synthetic controller buttons and explicit test approval.

To check the SDL-free dispatcher locally without a window station or worker process,
compile the standalone fixture with a C++17 compiler.

```sh
probe=$(mktemp -d)
c++ -std=c++17 -O2 -Wall -Wextra -Werror -DSTREAMING_MEDIA_HEADLESS \
  -Iclient/include -Iruntime/native/external runtime/native/external/input_worker.cpp \
  runtime/tests/fixtures/headless-desktop.cpp -o "$probe/desktop"
"$probe/desktop"
```
