# Plugin network lifecycle

Vibeshine alone decides whether a failure is critical enough to reject a stream request or terminate an active stream. Preserve the plugin developer's choice to warn and allow a safe default, or override its fallback and request failure for a compelling reason. The plugin must identify the registered condition and explain which requirement its fallback would violate. The host verifies the evidence, considers viable alternatives, and audits its decision for the affected target.

- Preserve the plugin-scoped `Network` capability. The plugin supplies the operation, endpoint and a log-safe `Purpose`. The host binds identity, checks grants, and returns its denial reason and audit ID.
- Preserve the distinction between `NetworkError::Denied`, `NetworkError::Io` and clean RTSP end-of-stream. A plugin's local error must not silently veto another request or end a host session.
- Keep RTSP response framing, refusal statuses and enforcement under host control. The current handler returns a successful structured response. Any future refusal API must carry a condition to host policy and preserve the host's resulting reason and audit ID.

See the [SDK networking guide](README.md). When working in the Vibeshine host checkout, read `docs/network-lifecycle.md` for evidence requirements, fallback policy, audit ordering and transport tests.

## Before committing an SDK or plugin change

Trace each changed operation and wrapper to the actual output, including successful early returns, idle results and fallback. Identify where the operation is fulfilled or which branch explains its failure, degradation or handoff. Check log safety, audit correlation and propagation through wrappers. Run the shared outcome scenarios through the affected entry point and test a dropped diagnostic, a missing explanation and recovery. Verify observable output independently wherever the interface permits it.
