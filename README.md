# containerd-shim-runsc-v2

A containerd shim for [gVisor](https://gvisor.dev), written in Rust. It runs
containers with `runsc`, like gVisor's own Go shim
(`containerd-shim-runsc-v1`), with less memory and fewer processes per pod:

| per pod, against the Go shim | Go | Rust |
|---|---|---|
| Shim memory (PSS) | 5.6 to 6.1 MiB | 0.63 to 0.65 MiB |
| Shim threads | 12 to 17 | 1 |
| Shim + runsc memory, idle pod | 31.5 to 32.2 MiB | 24.2 to 24.7 MiB |
| Pod start / stop / exec through CRI | | 16 to 28% faster |

Measured on containerd 2.0, 2.1 and 2.4; see
[docs/BENCHMARK.md](docs/BENCHMARK.md) for the method, the full results and
their limits.

It also supports containerd's **shim sandboxer** (`sandboxer = "shim"`), in
which a pod runs without a pause container.

## Quick start

On an x86_64 host with cgroup v2 and containerd 2.0+ running as a service:

```sh
# 1. runsc, with its helper binaries (gvisor-bin/ must sit next to runsc).
V=20261123.2
mkdir gvisor && curl -fsSL https://storage.googleapis.com/gvisor/releases/release/$V/x86_64/gvisor.tar.bz2 | tar -xj -C gvisor
sudo install -m 0755 gvisor/runsc /usr/local/bin/
sudo cp -r gvisor/gvisor-bin /usr/local/bin/

# 2. The shim.
cargo build --release -p containerd-shim-runsc-v2
sudo install -m 0755 target/release/containerd-shim-runsc-v2 /usr/local/bin/

# 3. Run a container in gVisor: dmesg prints gVisor's boot messages.
#    ctr needs no containerd config for this.
sudo ctr image pull docker.io/library/busybox:latest
sudo ctr run --rm --runtime io.containerd.runsc.v2 docker.io/library/busybox:latest hello dmesg
```

For Kubernetes (CRI), add the runtime to containerd's config and a
RuntimeClass, as in [Configure containerd](#configure-containerd) below,
and set `runtimeClassName` in the pod spec.

## Requirements

- Linux with **cgroup v2**.
- **containerd 2.0 or later**. Shim-sandboxer mode needs containerd 2.4 or
  later.
- **runsc**, a recent release (tested with release-20261123.2).

## Build

```sh
cargo build --release -p containerd-shim-runsc-v2
sudo install -m 0755 target/release/containerd-shim-runsc-v2 /usr/local/bin/
```

The toolchain is pinned in `rust-toolchain.toml`. The binary, about
1.7 MB, depends only on glibc.

## Configure containerd

The runtime type is `io.containerd.runsc.v2`, so the binary must be named
`containerd-shim-runsc-v2` and be on containerd's `PATH`, or set
`runtime_path`. It can be installed next to the Go shim; if the Go shim
already has the `runsc` handler, give these handlers other names (for
example `runsc-v2`) and use those in the RuntimeClass.

In containerd's `config.toml` (version 3; a version 2 config uses the
`io.containerd.grpc.v1.cri` plugin path instead):

```toml
# Pods with a pause container (works on containerd 2.0+).
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.runsc]
  runtime_type = "io.containerd.runsc.v2"
  # Lets dev.gvisor.* pod annotations reach the sandbox.
  pod_annotations = ["dev.gvisor.*"]
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.runsc.options]
  TypeUrl = "io.containerd.runsc.v1.options"
  ConfigPath = "/etc/containerd/runsc.toml"

# Pods without a pause container (containerd 2.4+).
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.runsc-shim]
  runtime_type = "io.containerd.runsc.v2"
  sandboxer = "shim"
  # Needed from containerd 2.5; before that, this handler passes
  # dev.gvisor.* pod annotations without it.
  pod_annotations = ["dev.gvisor.*"]
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.runsc-shim.options]
  TypeUrl = "io.containerd.runsc.v1.options"
  ConfigPath = "/etc/containerd/runsc.toml"
```

For Kubernetes, add a RuntimeClass per handler:

```yaml
apiVersion: node.k8s.io/v1
kind: RuntimeClass
metadata: {name: gvisor}
handler: runsc
```

Without CRI: `ctr run --runtime io.containerd.runsc.v2 ...`.

## Shim configuration

`ConfigPath` points at a TOML file. Every key is optional:

```toml
binary_name = "/usr/local/bin/runsc"   # default: runsc on PATH
root = "/run/containerd/runsc"         # runsc --root is <root>/<namespace>
log_level = "debug"                    # the shim's own log
log_path = "/var/log/runsc/%ID%.shim.log"
io_uid = 0                             # owner of the stdio pipes
io_gid = 0

[runsc_config]                         # passed to runsc as --key=value
  debug = "true"
  debug-log = "/var/log/runsc/%ID%/"
```

The file is the same format as the Go shim's. Keys the Go shim used that
have no effect here (`grouping`, `shim_cgroup`,
`enable_hibernate_server`) are accepted and ignored. Unlike the Go shim,
this shim reads no config from fixed paths; only `ConfigPath` is used.

## Differences from the Go shim

The shim behaves like the Go shim in everything containerd and the kubelet
can see, except:

- **Not supported:** checkpoint and restore, cgroup v1, and containerd
  before 2.0.
- **Added:** containerd's Sandbox API (shim sandboxer mode).
- **Fixed:** bugs found in the Go shim while porting it, such as the 5 s
  delay on every `ctr run -d`, lost exit codes, and exited containers
  reported as exit 255 after a containerd restart. Each is listed in
  [docs/GO-BUGS.md](docs/GO-BUGS.md), and each deliberate change in
  behavior in [docs/DESIGN.md](docs/DESIGN.md) section 10.
- One shim process per pod, always: since containerd 2.0, containerd sends
  every container of a pod to the pod's shim itself.

## Testing

- `cargo test --workspace`: unit tests.
- `tests/integration/run.sh`: containerd with real runsc, both through
  `ctr` and CRI, on containerd 2.0, 2.1 and 2.4. Can run the same cases
  against the Go shim and compare.
- `tests/k8s/run.sh`: a single-node k3s cluster with both modes (changes
  the host; meant for CI).
- `fuzz/`: cargo-fuzz targets for the ttrpc server and the parsers.
- `tests/bench/bench.sh`: the benchmark.

[tests/README.md](tests/README.md) has the setup. CI runs all but the
benchmark on every push; the benchmark runs on demand.

## Documentation

- [docs/DESIGN.md](docs/DESIGN.md): how the shim works and why.
- [docs/GO-BUGS.md](docs/GO-BUGS.md): bugs found in the Go shim.
- [docs/BENCHMARK.md](docs/BENCHMARK.md): performance against the Go shim.

## License

Apache License 2.0; see [LICENSE](LICENSE).
