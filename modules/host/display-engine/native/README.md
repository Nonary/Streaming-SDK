# Display Engine v2

The portable engine under `src/platform/windows/display_helper_v2` comes from
`~/sources/vibeshine` at `eea23ef240faa05c9fc98afd8e08ba0671115eee`. It includes
the state machine, apply and verification operations, topology and snapshot
policies, and asynchronous dispatcher. The port replaces Boost's
case-insensitive comparator with a local ASCII comparator and uses the upstream
portable Windows type declarations on Linux.

`owned_output.cpp` adapts the v2 apply and verification operations to a Linux
connector whose baseline is disconnected. The control broker owns that
baseline for the lifetime of the connection. The Rust plugin owns that
connection, checks the compositor's results, and returns an SDK operation
disposition to Core. Linux uses connector retirement for restoration. Global
Windows topology recovery, golden snapshots, and scheduled tasks require the
Windows platform adapter from the original helper.

The minimal libdisplaydevice source and headers come from Vibeshine's checkout
at `a489019c0017226ffd438bee262c08a6c7fa9127`. The JSON headers are nlohmann/json
3.11.3. Licenses are included next to their respective sources.
