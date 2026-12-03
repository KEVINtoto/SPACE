"""Boot ordering and retained desktop services on the agent-sandbox template."""

import json
import shlex
from time import monotonic
from typing import TypedDict

import space_smoke as smoke

TEMPLATE = "agent-sandbox"
APPS = ("xvfb", "wm", "browser", "browserd", "computerd")
UNITS = (
    "agent-sandbox-init.service",
    "spaced.service",
    *(f"space-runtime@{app}.service" for app in APPS),
)
READY = (
    " && ".join(f"systemctl is-active --quiet {unit}" for unit in UNITS)
    + " && test -f /run/agent-init/ready && printf ready"
)
# Run the probe through the Native command transport as the ordinary guest user.
PROBE = """\
import json
import os
import subprocess
import sys
from pathlib import Path

def unit_properties(unit, *fields):
    command = ["systemctl", "show", unit, *(f"--property={name}" for name in fields)]
    output = subprocess.check_output(command, text=True)
    return dict(line.split("=", 1) for line in output.splitlines())

units = {
    unit: unit_properties(unit, "InvocationID", "ActiveEnterTimestampMonotonic")
    for unit in sys.argv[1:]
}
workloads = unit_properties(
    "space-workloads.service", "ControlGroup", "MemoryMax", "TasksMax", "CPUWeight"
)
process_cgroup = next(
    line.removeprefix("0::")
    for line in Path("/proc/self/cgroup").read_text().splitlines()
    if line.startswith("0::")
)
memory_kib = int(Path("/proc/meminfo").read_text().splitlines()[0].split()[1])
boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
print(json.dumps({
    "units": units,
    "limits": workloads,
    "memory_kib": memory_kib,
    "page_size": os.sysconf("SC_PAGE_SIZE"),
    "process_cgroup": process_cgroup,
    "process_uid": os.getuid(),
    "boot": boot,
}))
"""
COMMAND = shlex.join(("python3", "-c", PROBE, *UNITS))


class GuestState(TypedDict):
    units: dict[str, dict[str, str]]
    limits: dict[str, str]
    memory_kib: int
    page_size: int
    process_cgroup: str
    process_uid: int
    boot: str


def _guest_state(test: smoke.CommandSandboxFixture) -> GuestState:
    output = test.run_command(COMMAND)
    test.verify(output.exit_code == 0, "could not inspect guest services", stderr=output.stderr)
    state: GuestState = json.loads(output.stdout)
    return state


@smoke.scenario(
    "native.agent_sandbox_desktop_restore",
    sandbox=smoke.SandboxConfig(template=TEMPLATE),
    templates=(TEMPLATE, f"{TEMPLATE}@sha256", f"{TEMPLATE}@blake3"),
    api_surfaces=("native",),
    tier="manual",
    manual_reason="requires an authorized Firecracker bench with the agent-sandbox release registered",
)
def agent_sandbox_desktop_restore(test: smoke.CommandSandboxFixture) -> None:
    """Guest initialization precedes Native commands and the desktop, workload limits
    are applied, and a durable suspend restores the same boot and app invocations.
    """

    with test.phase("check initialized guest services and workload limits"):
        test.wait_until_command_matches(
            READY,
            stdout="ready",
            timeout=90,
            failure_message="the desktop services did not become ready",
        )
        before = _guest_state(test)
        units = before["units"]
        started = {
            unit: int(properties["ActiveEnterTimestampMonotonic"])
            for unit, properties in units.items()
        }
        init_finished = started["agent-sandbox-init.service"]
        test.verify(
            init_finished > 0 and all(init_finished <= started[unit] for unit in UNITS[1:]),
            "spaced or a desktop application became active before guest initialization",
            started=started,
        )
        test.record("desktop_units_active_ms_since_boot", max(started.values()) / 1000)
        limits = before["limits"]
        memory_max = int(limits["MemoryMax"]) if limits["MemoryMax"].isdigit() else 0
        control_group = limits["ControlGroup"]
        test.verify(
            limits["TasksMax"] == "512"
            and limits["CPUWeight"] == "50"
            and memory_max > 0
            and abs(2 * memory_max - before["memory_kib"] * 1024) <= 2 * before["page_size"]
            and control_group.startswith("/")
            and before["process_cgroup"].startswith(f"{control_group}/")
            and before["process_uid"] != 0,
            "the Native command did not run under the configured workload limits",
            limits=limits,
            process_cgroup=before["process_cgroup"],
        )

    with test.phase("suspend durably"):
        test.suspend_durably()

    with test.phase("restore the suspended desktop"):
        restore_started = monotonic()
        test.wake_from_durable_suspend()
        test.wait_until_command_matches(
            READY,
            stdout="ready",
            timeout=30,
            failure_message="the restored desktop did not become ready",
        )
        test.record("desktop_restore_ready_ms", (monotonic() - restore_started) * 1000)
        after = _guest_state(test)
        test.verify(
            before["boot"] == after["boot"] and before["units"] == after["units"],
            "a cold boot or service restart replaced the resident desktop",
            before=before["units"],
            after=after["units"],
        )
