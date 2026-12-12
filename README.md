# cdct — the conductor

<!-- ccid:security:begin (rendered by ccid render; do not edit by hand) -->
**Security and dependencies:** watched by Renovate (with OSV vulnerability alerts); an update is merged only when its tests pass. See the [security policy](SECURITY.md).
<!-- ccid:security:end -->

`cdct` is the decision engine for RAM and the exclusive GPU. It decides; it
never executes. It opens no device, starts no guest, binds no driver and runs no
host tool. Its inputs are facts (parsed text and observed state), its output is
a decision or a typed plan, and its only persistence is the holder table behind
an exclusive file lock.

## What it decides

- **One kernel owns the card.** The GPU belongs to `Host` or exactly one
  `Guest(InstanceId)`. A switch request names the target kernel and produces a
  typed, ordered plan for the runtime.
- **Host tenants share the card by ladder.** The rungs are
  `GpuLadder::Desktop`, `Interactive` and `BestEffort` (serialized in the
  platform's snake case, for example `gpu-interactive`). The four starvation
  signals (`PodNotReady`, `DesktopGttSpill`, `RegistrationZombie`,
  `BrokerModelStarved`) are typed inputs. The one arbitration rule names the
  lowest-priority running tenant to scale to zero.
- **RAM waits, never displaces.** A GPU VM takes a fixed claim (24 GiB by
  default). It is admitted when the guard's headroom covers it, where headroom
  is `MemAvailable` plus reclaimable ZFS ARC capped at `size - c_min`. A
  shortfall waits, or is declined when the pinned claim exceeds physical RAM.
  Swap may cover a bounded gap only while memory PSI is calm.
- **One writer, pushed events.** The daemon (`cdct serve`) owns the holder table
  behind an exclusive file lock. Every change is written there and pushed to
  subscribers. A subscriber blocks on pushed replies; nothing polls.
- **Facts, not reads.** `/proc/meminfo`, ZFS `arcstats` and
  `/proc/pressure/memory` are parsed by pure functions from text. One thin
  `reader` module reads the files; tests feed fixture text or a facts document.

## Boundaries

- It never executes: no `virsh`, `zfs`, `systemctl`, no device bind, no guest
  call, no pod scale. A plan and a repair are data for `cwld` and the drivers.
- It does not gate on CPU. A `CpuClaim` is data that `cwld` applies as a quota;
  admission gates RAM and pressure only.
- It holds no host data (PCI addresses, serials, hostnames, IPs, VM names).

## Family integration

- It depends on `cdrv`, which supplies the contract types shared with the
  drivers: `KernelOwner`, `GpuLadder`, `GuestOs`, `InstanceClass`, `InstanceId`,
  `InstanceState`, `Timestamp`, `Event`, `EventLog`, `HolderId`, `LeaseId`,
  `Severity`, `Source`, `Subject` and `StopMode`.
- Plans, repairs, `record_displaced`, `completed` and `pressure` reports are
  exchanged with the executor `cwld` and the drivers, which perform the actions.
  Instance identifiers are shared with `cwld` and the drivers.
- The family repository `nixgpu` (priority-based sharing of one GPU) consumes
  `cdct`.

## Public interface

### Command line

Global options; `clap` accepts them before or after the subcommand.

| Option | Value | Used by | Meaning |
| --- | --- | --- | --- |
| `--endpoint <ENDPOINT>` | path, `unix:<path>` or `device:<path>` | `status`, `switch`, `watch` | Daemon endpoint; defaults to the configured socket. |
| `--config <PATH>` | file | all | Configuration file. Without it, `$CDCT_CONFIG` is used when it exists, else the built-in defaults. |
| `--state <PATH>` | file | `serve`, `plan switch` | Holder table. Precedes `$CDCT_STATE` and the configuration's `state`. |
| `--policy <PATH>` | file | `serve`, `plan switch` | Policy JSON; missing fields keep their defaults. Overrides the configuration's `policy`. |

| Command | Arguments and flags | Meaning |
| --- | --- | --- |
| `serve` | `--socket <PATH>` | Run the daemon. `--socket` overrides the configured local socket. Unix hosts only. |
| `status` | `--json` | Ask the daemon who holds the card and what each configured target would do. |
| `switch <NAME>` | `--json` | Switch the card. `NAME` is a configured target name, `host`, or `guest:<instance>`. |
| `watch` | `--json` | Print the daemon's pushed replies until interrupted. |
| `plan switch <KERNEL>` | `--facts <PATH>`, `--json` | Decide a switch offline; changes nothing. `KERNEL` is a configured target name, `host` or `guest:<instance>`. |

`cdct switch` resolves a configured target name; `host` and `guest:<instance>`
are always accepted. A name the client's own configuration does not know is
looked up in the targets the daemon advertises in its status. `plan switch`
resolves names through the client's configuration only.

Exit status for `switch` and `plan switch`: `0` plan or already held, `2` wait,
`3` decline, `1` error.

The separate `cdct-tray` binary takes only `--config <PATH>` (or
`--config=<PATH>`); without it, `$CDCT_CONFIG` is used when it exists, else the
defaults.

### Environment variables

| Variable | Used by | Meaning |
| --- | --- | --- |
| `CDCT_CONFIG` | all binaries | Configuration file used when `--config` is absent. |
| `CDCT_STATE` | `serve`, `plan switch` | Holder table used when `--state` is absent; precedes the configuration's `state`. |
| `CDCT_ENDPOINT` | `cdct-tray` | Endpoint override, parsed as `unix:<path>`, `device:<path>` or a bare socket path. |
| `LISTEN_FDS` | `serve` | systemd socket activation: the first inherited Unix listener is served instead of binding `socket`. |

### Cargo features

| Feature | Default | Effect |
| --- | --- | --- |
| `default` | yes | No features; the daemon and CLI build without a GUI dependency. |
| `tray` | no | Enables `tray-icon` (its `ksni` backend) and `winit`, and builds `cdct-tray`. |

### Configuration file

One JSON file serves the daemon and its clients. Every field is optional and a
missing field keeps its default.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `state` | path | `/var/lib/cdct/holders.json` | Persisted holder table. |
| `socket` | path | `/run/cdct/control.sock` | Local control socket the daemon binds unless socket-activated. |
| `host` | string | `localhost` | Host name carried in events. |
| `gpu_device` | string | `gpu` | The card's name in the hardware inventory, never an address. |
| `proc_root` | path | `/proc` | Root the memory guard reads. |
| `facts` | path or `null` | `null` | Optional facts document in the format `plan switch --facts` reads. |
| `socket_mode` | integer | `432` (`0o660`) | Mode of every socket the daemon binds itself. |
| `socket_gid` | integer or `null` | `null` | Group that owns those sockets, when set. |
| `policy` | object | defaults below | Decision policy; `--policy` overrides it. |
| `instances` | array | `[]` | Instances the daemon knows. |
| `targets` | array | `[]` | Kernels the CLI names and the tray offers. |
| `tenants` | array | `[]` | Host tenants used when no facts document reports them. |

`instances` entries:

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `id` | `InstanceId` | required | Instance identifier shared with `cwld` and the drivers. |
| `class` | `InstanceClass` | required | Instance class (`cdrv`). |
| `guest_os` | `GuestOs` | required | Guest OS (`cdrv`). |
| `install` | string or `null` | `null` | Install (disk) identity; two profiles on one install never run together. |
| `memory_mib` | integer or `null` | `null` | Fixed memory claim, when the class has one. |
| `resident_mib` | integer or `null` | `null` | Memory held while stopped or idle, when known. |
| `channel` | path or `null` | `null` | Host path of the guest's virtio-serial channel; the daemon listens here. |

`targets` entries:

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `name` | string | required | CLI name (`macos`, `windows`, `linux`, ...). |
| `label` | string | required | Tray entry text ("Boot macOS"). |
| `holder` | string | `""` | Label shown while this kernel holds the card; empty means `name`. |
| `kernel` | `KernelOwner` | required | `"host"` or `{"guest":"<instance>"}`. |

`tenants` entries:

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `id` | string | required | Tenant name in the platform. |
| `ladder` | `GpuLadder` | required | Ladder rung, for example `gpu-interactive`. |

`policy` keys:

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `memory.gpu_vm_claim_mib` | integer | `24576` | Fixed claim of every GPU VM, in MiB. |
| `memory.swap.enabled` | boolean | `true` | Whether swap may cover a gap. |
| `memory.swap.max_gap_mib` | integer | `8192` | Largest gap swap may cover, in MiB. |
| `memory.swap.some_avg10_limit` | number | `10.0` | PSI `some avg10` at or below which swap is acceptable, in percent. |
| `memory.swap.full_avg10_limit` | number | `5.0` | PSI `full avg10` at or below which swap is acceptable, in percent. |
| `gpu.vram_full_fraction` | number | `0.85` | VRAM-used fraction above which the card counts as full. |
| `gpu.gtt_delta_bytes` | integer | `67108864` | GTT growth per tick below which spill is noise, in bytes. |
| `gpu.grace_ticks` | integer | `2` | Consecutive starved ticks before a signal justifies a kill. |
| `gpu.cooldown_secs` | integer | `18` | Time after a reclaim before the next ladder action. |
| `gpu.desktop_priority` | integer | `2000000` | Synthetic priority of the desktop session. |
| `gpu.broker_priority` | integer | `1000` | Synthetic priority of the broker model-load signal. |
| `gpu.guard_grace_ticks` | integer | `5` | Consecutive zero observations before a device plugin restart. |
| `gpu.guard_cooldown_secs` | integer | `300` | Time after a device plugin restart before the next one. |

A missing policy field keeps its default, so a policy file names only what the
deployment changes.

#### Facts document

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `meminfo` | string | required | Contents of `/proc/meminfo`. |
| `arcstats` | string or `null` | `null` | Contents of the ZFS `arcstats` file, when the host has ZFS. |
| `pressure_memory` | string | required | Contents of `/proc/pressure/memory`. |
| `gpu` | `GpuState` | empty state | Observed card: `device`, `owner`, `bound_to_vfio`, `vram` (`used_bytes`, `total_bytes`), `tenants` and `instances`. |

The daemon adds the configured instances a facts document does not mention.
Without a facts document, memory is read live from `proc_root` and the host
tenants come from `tenants` (running while the host owns the card, stopped
otherwise).

## Minimal usage

```json
{
  "socket": "/run/cdct/control.sock",
  "targets": [
    {"name": "linux", "label": "Back to Linux", "holder": "Linux", "kernel": "host"},
    {"name": "macos", "label": "Boot macOS", "holder": "macOS", "kernel": {"guest": "mac"}}
  ],
  "tenants": [
    {"id": "llm/example-broker", "ladder": "gpu-interactive"}
  ]
}
```

```sh
cdct serve --config /etc/cdct/config.json
cdct status
cdct switch macos
cdct switch host --json
cdct watch
cdct plan switch guest:mac --facts facts.json
```

## The daemon

`cdct serve` takes the exclusive holder-table lock (a second daemon on the same
host reports the conflict immediately), loads the table, binds the local control
socket and one listener per configured instance `channel`. It creates parent
directories and replaces a stale socket file left by a killed daemon.

An inherited systemd socket keeps the mode and group of its unit. The daemon's
`socket_mode` and `socket_gid` apply only to sockets it binds itself, including
the guest channels.

A request on a guest channel is identified by that channel (`Channel::Guest {
instance }`); no credential travels with it.

## The GPU panel

`cdct panel` serves the live page of the node that carries the card, from inside a
pod: `GET /api/state` answers one JSON snapshot, `GET /` the page that draws it,
every other path 404 and every other method 501. Three samplers fill the
snapshot: the memory of the card with the most VRAM from sysfs every two
seconds (900 samples), the amdgpu records of the kernel log from the moment the
panel started (the last 200, counted as page faults, ring timeouts and resets),
and the GPU tenants (`MANAGED_LABEL`), the pods of `PANEL_NS` and the GPU
resources of every node from the Kubernetes API every five seconds, with the
pod's service account. Every path is a flag with the in-pod default; `--name`
is the name the page shows. It reads and never writes.

The contract is `tests/it/panel.rs`: it runs the panel as a child process on
recorded inputs (a sysfs tree, a kernel log file, a fake API) for a node
without a card, an idle card and a faulting card. `CDCT_PANEL_UNDER_TEST` runs
another implementation with the same arguments against it; the panel this one
replaced passed it unchanged.

## Protocol

One JSON message per line. A request carries a `request` tag:

| Request | Fields | Accepted on |
| --- | --- | --- |
| `status` | none | any channel |
| `plan_switch` | `target` (`KernelOwner`) | any channel |
| `switch` | `target` (`KernelOwner`) | any channel |
| `subscribe` | none | any channel |
| `record_displaced` | `displaced` (array of `{tenant, ladder, replicas}`) | local socket |
| `completed` | `target` (`KernelOwner`) | local socket |
| `pressure` | `observation` (`vram`, `tenants`, `signals`) | local socket |

A reply carries a `reply` tag:

| Reply | Fields |
| --- | --- |
| `status` | `status` |
| `subscribed` | `channel`, `status` |
| `plan` | `outcome` |
| `switch` | `outcome` |
| `granted` | `plan` |
| `recorded` | `holder` |
| `completed` | `owner` |
| `pressure` | `ladder`, `restore`, `restart_plugin`, `wake_at` |
| `event` | `event` |
| `error` | `message` |

```json
{"request":"status"}
{"request":"switch","target":{"guest":"mac"}}
{"request":"plan_switch","target":"host"}
{"request":"subscribe"}
{"request":"record_displaced","displaced":[{"tenant":"a","ladder":"gpu-desktop","replicas":2}]}
{"request":"completed","target":"host"}
{"request":"pressure","observation":{"vram":null,"tenants":[],"signals":[]}}
```

A single question receives one `status`, `plan` or `switch` reply, or an
`error`. A subscription first receives `subscribed`; afterwards every granted
switch is pushed as `granted` with the same plan the switcher received, then one
`event` per change, then a fresh `status`. An executor runs the plans it receives
this way; the tray ignores `granted`, and `cdct watch` prints it.

`record_displaced` carries the live replica counts the executor read before
stopping tenants. When a guest owns the card, the daemon replaces the displaced
list of that guest's card holder, saves the table, pushes a fresh `status` and
answers `{"reply":"recorded","holder":"card-<instance>"}`. When the host owns the
card, it updates the matching shed entry and answers
`{"reply":"recorded","holder":"shed"}`. It answers `error` when no card holder
exists or no entry matched. The daemon holds the writer lock; `plan switch`
reads the table without taking it.

`completed` reports that a granted plan ran to its end. A switch to a guest
takes the card at the grant. A switch back to the host is only granted: the
guest keeps the card, and its displaced list, until `completed` with
`"target":"host"` releases it. A failed return can therefore be asked for again.
The answer is `{"reply":"completed","owner":"host"}`.

`pressure` reports what the executor observed at an event, each starvation
signal carrying how many consecutive observations it has lasted. The daemon
runs the live ladder on it at the event, never on a timer:

- **guard**: a guarded resource read zero for `guard_grace_ticks` (5)
  observations while the host owns the card means the device plugin lost its
  registration; the grant is one `restart_device_plugin` step, then
  `guard_cooldown_secs` (300 s). A registration zombie never sheds a tenant.
- **shed**: `decide_ladder` names the lowest running tenant below a graced
  starvation signal while the card is above `vram_full_fraction`; the grant is
  one `stop_host_tenant` step, then `cooldown_secs` (18 s). The tenant is listed
  as displaced so the executor records its live count; while the host owns the
  card the count is stored in the table's `shed` list.
- **restore**: the first observation after a shed's cooldown measures what it
  freed (VRAM in use at the shed minus VRAM in use now). A shed tenant returns,
  highest rung first and one per cooldown, when no signal is graced, the card is
  not full and that much VRAM is free again; the grant is one
  `start_host_tenant` step with the recorded replicas.

`wake_at` is the end of the running cooldown while a shed tenant still waits;
it is a deadline for the next observation, not a poll.

A guest plan moves Sunshine right before `hand_over_card` (the host's Sunshine
holds the video encoder); a host plan ends with `sunshine_follows`.

## Library

The crate exposes the following modules (all public; `daemon` is Unix-only):

| Module | Purpose |
| --- | --- |
| `client` | Client side of the protocol: connect, ask, subscribe. |
| `config` | Configuration: paths, instances and named kernels. |
| `daemon` | `cdct serve`: the one writer, its listeners and pushed events. |
| `describe` | Plain-language descriptions of decisions, status and events. |
| `engine` | `Conductor`, the decision engine that fronts the other modules. |
| `facts` | Pure parsers for `/proc/meminfo`, ZFS `arcstats` and memory PSI. |
| `gpu` | One-kernel model, the platform ladder and the starvation signals. |
| `holders` | The holder table and its single-writer store. |
| `ladder` | Live ladder guard, shed and restore decisions. |
| `memory` | The ported memory guard and RAM admission. |
| `panel` | `cdct panel`: the live GPU page (card memory, amdgpu kernel records, GPU pods). |
| `plan` | Switch, shed, restore and guard plans as ordered steps. |
| `policy` | Every threshold as data, with defaults. |
| `protocol` | The JSON-lines request and reply types. |
| `reader` | The thin module that reads the host files. |
| `reconcile` | Rebuild the holder table from observed facts. |
| `tray` | The tray's menu model as pure data. |

The main entry point is `Conductor`, holding a `Policy`:

```rust
use cdct::{Conductor, Policy};

let conductor = Conductor::new(Policy::default());
assert_eq!(conductor.policy().memory.gpu_vm_claim_mib, 24 * 1024);
```

`Conductor` exposes `memory`, `ladder`, `switch` and `reconcile`. The root
re-exports the principal types, including `Config`, `Client`, `Endpoint`,
`Policy`, `MemorySnapshot`, `GpuState`, `KernelOwner`, `GpuLadder`,
`SwitchOutcome`, `SwitchPlan`, `HolderTable`, `HolderStore`, `Request`, `Reply`
and `DaemonStatus` (the protocol's `Status`).

The reconcile pass rebuilds a table from an `ObservedHost` and returns repairs;
the daemon does not call it automatically.

## Building and testing

The package is a Rust library with two binaries (`cdct`, and `cdct-tray` behind
the `tray` feature); `Cargo.toml` sets edition 2024 and `.prototools` selects
the stable toolchain.

```sh
cargo build
cargo build --features tray --bin cdct-tray
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --features tray -- -D warnings
cargo test
```

`tests/it/main.rs` is the integration test binary; its modules are `config`,
`daemon` (Unix), `ladder`, `protocol` and `tray`. They cover the guard
arithmetic, RAM admission and refusal reasons, the one-kernel switch plans and
their step order, the ladder under each starvation signal, the live shed and
restore path, the holder store's single writer, the protocol round-trips, the
daemon over a temporary Unix socket, the guest channel that identifies its
instance, and the tray menu model without a display.

CI is declared in `.ci/ccid.toml` and rendered into `.forgejo/workflows/`. The
`verify` job runs the `rust` check with the `fmt`, `test` and `clippy` actions and the
`portable-paths` check that ccid adds to every repository (report mode).

`deny.toml` configures a permissive-only dependency-license policy for
`cargo-deny`, with an exception for this crate's own licence.

### cdrv

`Cargo.toml` names `cdrv` by its git URL and the lock file pins the revision, so
the crate builds from the URL alone. To develop against a sibling checkout, pass
a patch on the command line rather than committing one:

```sh
cargo --config 'patch."https://git.corbet.ch/corbet-infra/cdrv.git".cdrv.path="../cdrv"' test
```

## Releases

Each release on this forge (`https://git.corbet.ch/corbet-infra/cdct/releases`) holds `SHA256SUMS` and two files:

| File | What it is |
|---|---|
| `cdct-v<version>-x86_64-unknown-linux-musl` | the daemon and the command line as one static executable |
| `cdct-tray-v<version>-x86_64-unknown-linux-gnu` | the tray client (feature `tray`), dynamic against glibc: it opens the Wayland and xkbcommon libraries at run time |

They are built only when a release is dispatched (`ccid release`), and packagers fetch them by version and checksum. The first release, 0.1.0, holds the
daemon only.

## License

`LGPL-3.0-only WITH LGPL-3.0-linking-exception`; see `LICENSE`.
