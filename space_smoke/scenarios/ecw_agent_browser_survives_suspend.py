"""The agent-browser template's boot-time browser, driven from inside the guest."""

import json
import shlex

import space_smoke as smoke
from space_smoke.runtime import SmokeConfigurationError

TEMPLATE = "agent-browser"
CHROMIUM = "/usr/local/bin/space-chromium"
PLAYWRIGHT_CORE = "/opt/playwright/node_modules/playwright-core"
DEVTOOLS = "http://127.0.0.1:9222"
SCRIPT_PATH = "/tmp/space-smoke-agent-browser.js"
# The boot app may still be starting when the sandbox first accepts commands;
# the template allows it 60 s, plus a restart.
BOOT_READY_TIMEOUT_SECONDS = 90
RESTORED_READY_TIMEOUT_SECONDS = 30

# Opens one page over DevTools and prints its title. Exiting drops the
# connection without closing the browser, so the page stays open.
OPEN_PAGE_SCRIPT = f"""\
const {{ chromium }} = require({json.dumps(PLAYWRIGHT_CORE)});
(async () => {{
  const browser = await chromium.connectOverCDP({json.dumps(DEVTOOLS)});
  const page = await browser.contexts()[0].newPage();
  await page.goto(process.argv[2]);
  process.stdout.write(await page.title());
  process.exit(0);
}})().catch((error) => {{
  console.error(error);
  process.exit(1);
}});
"""

READY_COMMAND = f"curl -fsS -o /dev/null {DEVTOOLS}/json/version && printf ready"
LISTENERS_COMMAND = "printf %s \"$(ss -Hltn 'sport = :9222' | awk '{print $4}' | sort -u)\""
PAGE_TITLES_COMMAND = (
    f"curl -fsS {DEVTOOLS}/json/list | python3 -c "
    + shlex.quote(
        "import json, sys; "
        "print('\\n'.join(sorted(t['title'] for t in json.load(sys.stdin) if t.get('type') == 'page')))"
    )
)


def _page_url(title: str) -> str:
    return f"data:text/html,<title>{title}</title>"


def _open_page(test: smoke.CommandSandboxFixture, title: str) -> None:
    result = test.run_command(
        f"node {shlex.quote(SCRIPT_PATH)} {shlex.quote(_page_url(title))}",
        timeout=60,
        failure_message="Playwright did not reach the boot browser",
    )
    test.expect_command(result, stdout=title)


@smoke.scenario(
    "ecw.agent_browser_survives_suspend",
    api_surfaces=("ecw", "native"),
    templates=(TEMPLATE,),
    tier="manual",
    manual_reason=(
        "Needs the agent-browser template published on the bench and selected with "
        "E2B_TEMPLATE=agent-browser; no CI pipeline builds that template yet."
    ),
)
def agent_browser_survives_suspend(test: smoke.CommandSandboxFixture) -> None:
    """The agent-browser template's boot browser answers DevTools on guest
    loopback only, the template's pinned Playwright drives it, and a page it
    opened is still open after a durable suspend and restore.
    """

    marker = f"space-smoke-agent-browser-{test.sandbox.sandbox_id}"

    with test.phase("confirm the agent-browser template"):
        probe = test.run_command_when_ready(f"test -x {CHROMIUM} && printf yes")
        if (probe.exit_code, probe.stdout) != (0, "yes"):
            raise SmokeConfigurationError(
                f"the sandbox has no {CHROMIUM}; run this scenario with E2B_TEMPLATE={TEMPLATE}"
            )

    with test.phase("wait for the boot browser"):
        test.wait_until_command_matches(
            READY_COMMAND,
            stdout="ready",
            timeout=BOOT_READY_TIMEOUT_SECONDS,
            failure_message="the boot browser did not answer DevTools",
        )

    with test.phase("DevTools listens on loopback only"):
        listeners = test.run_command(LISTENERS_COMMAND)
        test.expect_command(listeners, stdout="127.0.0.1:9222")

    with test.phase("open a page with the template's Playwright"):
        written = test.run_command(
            f"cat > {shlex.quote(SCRIPT_PATH)} <<'SPACE_SMOKE_JS'\n{OPEN_PAGE_SCRIPT}SPACE_SMOKE_JS\n"
        )
        test.verify(
            written.exit_code == 0,
            "failed to write the Playwright script",
            command_stderr=written.stderr,
        )
        _open_page(test, f"{marker}-before")

    with test.phase("suspend and restore the sandbox"):
        test.suspend_durably()
        test.wake_from_durable_suspend()

    with test.phase("the page opened before suspend is still open"):
        test.wait_until_command_matches(
            READY_COMMAND,
            stdout="ready",
            timeout=RESTORED_READY_TIMEOUT_SECONDS,
            failure_message="the restored browser did not answer DevTools",
        )
        titles = test.run_command(PAGE_TITLES_COMMAND)
        test.verify(
            titles.exit_code == 0 and f"{marker}-before" in titles.stdout.splitlines(),
            "the page opened before suspend was not open after restore",
            expected_title=f"{marker}-before",
            command_exit_code=titles.exit_code,
            command_stdout=titles.stdout,
            command_stderr=titles.stderr,
        )

    with test.phase("the restored browser opens a new page"):
        _open_page(test, f"{marker}-after")
