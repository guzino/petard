# Firecracker sandbox sketch (Phase 3)

Optional stronger isolation when a Linux+KVM host is available. Docker Desktop on Windows does **not** run this path.

## Layout (planned)

```text
sandbox/firecracker/
  README.md          # this file
  run-fc.sh          # start Firecracker with a rootfs that launches petard-control
  fc-config.json     # example machine config (vsock/tap)
```

## Bring-up outline (Linux KVM)

1. Build a minimal rootfs that contains `petard-control`, `hello`, and busybox/systemd.
2. Obtain a Firecracker-compatible kernel (`vmlinux`).
3. Configure one vCPU, small memory, vsock or tap for MCP port 7400.
4. Start Firecracker; from the host, connect the agent to the forwarded MCP endpoint.
5. Export `PETARD_SANDBOX=firecracker` (or `--sandbox-backend firecracker`) so IR provenance records the backend.

## Equivalent today

Use `docker-compose.strong.yml` overlay (`PETARD_SANDBOX=strong-docker`) until a KVM host is wired. The MCP tool surface is identical.
