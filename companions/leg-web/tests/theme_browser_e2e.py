#!/usr/bin/env python3
"""Exercise theme composition, selection recovery, and shared Web behavior."""

from __future__ import annotations

import argparse
import asyncio
import base64
import json
import os
import signal
import tempfile
from pathlib import Path
from urllib.parse import urlsplit

from playwright.async_api import async_playwright

import browser_e2e as common


ONE_PIXEL_PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
)


async def wait_theme(page, theme_id: str) -> None:
    await common.wait_theme_mounted(page, theme_id)
    await page.wait_for_function(
        "() => { const selector = document.querySelector('select[aria-label=\"Interface theme\"]'); "
        "return selector && !selector.disabled; }",
        timeout=15000,
    )


async def wait_placeholder(page, expected: str) -> None:
    await page.wait_for_function(
        "expected => document.querySelector('#prompt')?.placeholder === expected",
        arg=expected,
    )


async def assert_placeholder_for_platform(
    browser, launch_url: str, extra_contexts, platform_name: str
) -> None:
    context = await browser.new_context(viewport={"width": 1280, "height": 800})
    extra_contexts.append(context)
    await context.add_init_script(
        "Object.defineProperty(navigator, 'userAgentData', {configurable: true, value: undefined});"
        f"Object.defineProperty(navigator, 'platform', {{configurable: true, value: {json.dumps(platform_name)}}});"
    )
    page = await context.new_page()
    await page.goto(launch_url, wait_until="load")
    await wait_theme(page, "default")
    expected = (
        "Enter for a new line · ⌘+Enter to send"
        if "mac" in platform_name.lower()
        else "Enter for a new line · Ctrl+Enter to send"
    )
    await wait_placeholder(page, expected)
    assert await page.locator("#send").count() == 0, platform_name
    await page.locator("select[aria-label='Interface theme']").select_option("fixture")
    await wait_theme(page, "fixture")
    await wait_placeholder(page, expected)
    assert await page.locator("#send").count() == 1, platform_name


async def assert_status_line_compact(page) -> None:
    await page.set_viewport_size({"width": 1670, "height": 895})
    layout = await page.evaluate(
        """() => {
          const line = document.querySelector('.conversation-status-line');
          const lineBounds = line.getBoundingClientRect();
          const visible = [...line.querySelectorAll('.status-line-item')].filter(item => {
            const style = getComputedStyle(item);
            return !item.hidden && style.display !== 'none' && item.getBoundingClientRect().width > 0;
          });
          return {
            limit: lineBounds.left + lineBounds.width * 0.6,
            items: visible.map(item => {
              const bounds = item.getBoundingClientRect();
              return {
                id: item.id || item.className,
                right: bounds.right,
                separator: getComputedStyle(item, '::before').content,
              };
            }),
          };
        }"""
    )
    assert len(layout["items"]) >= 2, layout
    assert all(item["right"] <= layout["limit"] + 1 for item in layout["items"]), layout
    assert all(item["separator"].replace('"', "") == "·" for item in layout["items"][1:]), layout
    await page.set_viewport_size({"width": 1280, "height": 800})


async def choose_theme(page, theme_id: str, *, wait_for_session: bool = True) -> None:
    session_id = None
    if wait_for_session:
        session_id = await page.evaluate("sessionStorage.getItem('leg-web-current-session')")
    await page.locator("select[aria-label='Interface theme']").select_option(theme_id)
    await wait_theme(page, theme_id)
    if session_id:
        await page.wait_for_function(
            "id => document.querySelector('#session-title')?.dataset.sessionId === id && "
            "document.querySelector('#connection-state')?.textContent === ''",
            arg=session_id,
            timeout=15000,
        )


async def start_session(page, workspace: Path) -> str:
    await page.locator("#workspace-input").fill(str(workspace))
    await page.locator("#start-form button[type=submit]").click()
    await page.locator("#conversation").wait_for(state="visible")
    return await page.evaluate("sessionStorage.getItem('leg-web-current-session')")


async def dispatch_file_drop(page, selector: str, name: str, mime_type: str, data: bytes) -> None:
    await page.locator(selector).evaluate(
        """(element, value) => {
          const transfer = new DataTransfer();
          transfer.items.add(new File([new Uint8Array(value.bytes)], value.name, {type: value.mimeType}));
          const event = new DragEvent('drop', {bubbles: true, cancelable: true, dataTransfer: transfer});
          element.dispatchEvent(event);
        }""",
        {"name": name, "mimeType": mime_type, "bytes": list(data)},
    )


async def dispatch_image_paste(page, name: str, data: bytes) -> None:
    await page.locator("#prompt").evaluate(
        """(element, value) => {
          const transfer = new DataTransfer();
          transfer.items.add(new File([new Uint8Array(value.bytes)], value.name, {type: 'image/png'}));
          const event = new Event('paste', {bubbles: true, cancelable: true});
          Object.defineProperty(event, 'clipboardData', {value: transfer});
          element.dispatchEvent(event);
        }""",
        {"name": name, "bytes": list(data)},
    )


async def inject_bind_failure(route, theme_id: str) -> None:
    response = await route.fetch()
    source = await response.text()
    binding = "bind(actions) { renderer.bind(actions); },"
    assert source.count(binding) == 1, f"could not find one {theme_id} bind method to fault-inject"
    source = source.replace(
        binding,
        f"bind(actions) {{ renderer.bind(actions); throw new Error('injected_{theme_id}_bind_failure'); }},",
        1,
    )
    await route.fulfill(response=response, body=source)


async def run(
    web_bin: Path, leg_bin: Path, supervisor_bin: Path, browser_name: str
) -> None:
    with tempfile.TemporaryDirectory(prefix="leg-web-themes-e2e-") as root_string:
        root = Path(root_string)
        workspace = root / "workspace"
        state_dir = root / "state"
        sessions_dir = state_dir / "sessions"
        workspace.mkdir()
        sessions_dir.mkdir(parents=True)
        (workspace / "xss-fixture.html").write_text(
            "<script>window.__legXss = true</script>\n"
            '<a href="javascript:fetch(\'/api/sessions/invalid/stop\',{method:\'POST\'})">unsafe</a>',
            encoding="utf-8",
        )
        outcome_id = "sess-151-outcomes"
        readonly_id = "sess-151-readonly"
        chronological_id = "sess-159-chronological"
        (sessions_dir / f"{outcome_id}.jsonl").write_text(
            common.long_history_fixture(outcome_id, count=5), encoding="utf-8"
        )
        (sessions_dir / f"{readonly_id}.jsonl").write_text("not json\n", encoding="utf-8")
        (sessions_dir / f"{chronological_id}.jsonl").write_text(
            common.chronological_history_fixture(chronological_id), encoding="utf-8"
        )

        provider, provider_lines = common.start_process(
            [os.fspath(common.FAKE_PROVIDER), "--scenario", "browser", "--workspace", str(workspace)]
        )
        host = None
        capability_host = None
        browser = None
        context = None
        extra_contexts = []
        try:
            provider_line = common.read_until(provider, provider_lines, "Listening:")
            provider_url = provider_line.split()[1].removesuffix("/v1/messages")
            provider_authority = urlsplit(provider_url).netloc
            host_env = os.environ.copy()
            host_env.update(
                {
                    "LEG_PROVIDER": "anthropic",
                    "ANTHROPIC_BASE_URL": provider_url,
                    "ANTHROPIC_API_KEY": "theme-e2e-not-a-secret",
                    "LEG_MODEL": "theme-fixture",
                    "LEG_MAX_RETRIES": "0",
                    "LEG_MAX_TOOL_ROUNDS": "2",
                    "LEG_BASH_TIMEOUT_SECS": "120",
                }
            )
            host, host_lines = common.start_process(
                [
                    str(web_bin), "--no-open", "--bind", "127.0.0.1:0",
                    "--state-dir", str(state_dir), "--leg-bin", str(leg_bin),
                    "--supervisor-bin", str(supervisor_bin),
                ],
                cwd=workspace,
                env=host_env,
            )
            launch_line = common.read_until(host, host_lines, "Open this one-time launch URL:")
            launch_url = launch_line.split(": ", 1)[1]
            authority = urlsplit(launch_url).netloc
            token = urlsplit(launch_url).fragment

            async with async_playwright() as playwright:
                browser, context, persistent_context = await common.launch_test_browser_context(
                    playwright, browser_name, root / "browser-profile"
                )
                await common.grant_clipboard_permissions(context, browser_name, f"http://{authority}")
                page = await context.new_page()
                requests: list[tuple[str, str, dict[str, object] | None]] = []
                page_errors: list[str] = []

                def record_request(request) -> None:
                    body = None
                    if request.method == "POST" and request.url.endswith("/submit"):
                        try:
                            body = request.post_data_json
                        except Exception:
                            body = None
                    requests.append((request.method, request.url, body))

                page.on("request", record_request)
                page.on("pageerror", lambda error: page_errors.append(str(error)))
                await page.goto(launch_url, wait_until="load")
                await wait_theme(page, "default")
                selector = page.locator("select[aria-label='Interface theme']")
                assert await selector.input_value() == "default"
                assert await selector.locator("option").count() == 2
                assert await page.locator("#send").count() == 0

                await assert_placeholder_for_platform(browser, launch_url, extra_contexts, "Win32")
                await assert_placeholder_for_platform(browser, launch_url, extra_contexts, "MacIntel")

                unknown_context = await browser.new_context(viewport={"width": 1280, "height": 800})
                extra_contexts.append(unknown_context)
                unknown_page = await unknown_context.new_page()
                unknown_requests: list[str] = []
                unknown_page.on("request", lambda request: unknown_requests.append(request.url))
                await unknown_page.add_init_script(
                    "sessionStorage.setItem('leg-web-theme', 'not-registered')"
                )
                await unknown_page.goto(launch_url, wait_until="load")
                await wait_theme(unknown_page, "default")
                assert await unknown_page.evaluate("sessionStorage.getItem('leg-web-theme')") == "default"
                assert not any("not-registered" in url for url in unknown_requests)

                fallback_attempts = 0

                async def break_fixture_html(route) -> None:
                    nonlocal fallback_attempts
                    fallback_attempts += 1
                    await route.abort()

                await page.route("**/themes/fixture.html", break_fixture_html)
                await selector.select_option("fixture")
                await page.locator("#theme-startup-error").wait_for(state="visible")
                assert "Fixture could not start" in await page.locator("#theme-startup-error").inner_text()
                await wait_theme(page, "default")
                assert fallback_attempts == 1
                assert await page.evaluate("sessionStorage.getItem('leg-web-theme')") == "default"
                await page.unroute("**/themes/fixture.html", break_fixture_html)
                await page.reload(wait_until="load")
                await wait_theme(page, "default")
                assert await page.locator("#theme-startup-error").is_hidden()
                assert await page.locator("#send").count() == 0

                session_default = await start_session(page, workspace)
                assert await page.locator("#workspace-warning").is_visible()
                await page.wait_for_function("document.querySelector('#connection-state')?.textContent === ''")
                await assert_status_line_compact(page)
                default_prompt = "TRIAL-CHINESE: default first line\n第二行 Ω"
                await page.locator("#prompt").fill(default_prompt)
                await page.locator("#prompt").evaluate(
                    """element => {
                      element.dispatchEvent(new CompositionEvent('compositionstart', {bubbles:true}));
                      element.dispatchEvent(new KeyboardEvent('keydown', {key:'Enter', ctrlKey:true, bubbles:true}));
                      element.dispatchEvent(new CompositionEvent('compositionend', {bubbles:true}));
                    }"""
                )
                assert (await asyncio.to_thread(common.host_snapshot, authority, token, session_default))["high_water"] == 0
                await common.send_with_keyboard(page)
                default_turn = await asyncio.to_thread(
                    common.wait_completed_submission, authority, token, session_default, 1
                )
                assert default_turn["session"]["turns"][0]["prompt"] == default_prompt, default_turn
                await common.wait_status(page, "Succeeded")

                failing_context = await browser.new_context(viewport={"width": 1280, "height": 800})
                extra_contexts.append(failing_context)
                failing_page = await failing_context.new_page()
                failed_default_requests: list[str] = []
                failing_page.on(
                    "request",
                    lambda request: failed_default_requests.append(request.url)
                    if request.url.endswith("/themes/default.css") else None,
                )

                async def break_default_css(route) -> None:
                    await route.abort()

                await failing_page.route("**/themes/default.css", break_default_css)
                await failing_page.goto(launch_url, wait_until="load")
                await failing_page.locator("#theme-startup-error").wait_for(state="visible")
                assert "Default theme could not start" in await failing_page.locator("#theme-startup-error").inner_text()
                await asyncio.sleep(0.25)
                assert len(failed_default_requests) == 1, failed_default_requests

                fixture_bind_context = await browser.new_context(viewport={"width": 1280, "height": 800})
                extra_contexts.append(fixture_bind_context)
                fixture_bind_page = await fixture_bind_context.new_page()
                fixture_bind_page_errors: list[str] = []
                fixture_module_requests: list[str] = []
                default_module_requests: list[str] = []
                fixture_bind_page.on("pageerror", lambda error: fixture_bind_page_errors.append(str(error)))
                fixture_bind_page.on(
                    "request",
                    lambda request: fixture_module_requests.append(request.url)
                    if request.url.endswith("/themes/fixture.js") else None,
                )
                fixture_bind_page.on(
                    "request",
                    lambda request: default_module_requests.append(request.url)
                    if request.url.endswith("/themes/default.js") else None,
                )
                await fixture_bind_page.add_init_script(
                    "sessionStorage.setItem('leg-web-theme', 'fixture')"
                )

                async def break_fixture_bind(route) -> None:
                    await inject_bind_failure(route, "fixture")

                await fixture_bind_page.route("**/themes/fixture.js", break_fixture_bind)
                await fixture_bind_page.goto(launch_url, wait_until="load")
                await fixture_bind_page.locator("#theme-startup-error").wait_for(state="visible")
                assert "Fixture could not start" in await fixture_bind_page.locator("#theme-startup-error").inner_text()
                await wait_theme(fixture_bind_page, "default")
                assert await fixture_bind_page.evaluate("sessionStorage.getItem('leg-web-theme')") == "default"
                await asyncio.sleep(0.25)
                assert len(fixture_module_requests) == 1, fixture_module_requests
                assert len(default_module_requests) == 1, default_module_requests
                assert not fixture_bind_page_errors, fixture_bind_page_errors

                default_bind_context = await browser.new_context(viewport={"width": 1280, "height": 800})
                extra_contexts.append(default_bind_context)
                default_bind_page = await default_bind_context.new_page()
                default_bind_page_errors: list[str] = []
                failed_fixture_bind_requests: list[str] = []
                default_bind_requests: list[str] = []
                default_bind_page.on("pageerror", lambda error: default_bind_page_errors.append(str(error)))
                default_bind_page.on(
                    "request",
                    lambda request: failed_fixture_bind_requests.append(request.url)
                    if request.url.endswith("/themes/fixture.js") else None,
                )
                default_bind_page.on(
                    "request",
                    lambda request: default_bind_requests.append(request.url)
                    if request.url.endswith("/themes/default.js") else None,
                )

                async def break_fixture_before_default_bind(route) -> None:
                    await inject_bind_failure(route, "fixture")

                async def break_default_bind(route) -> None:
                    await inject_bind_failure(route, "default")

                await default_bind_page.add_init_script(
                    "sessionStorage.setItem('leg-web-theme', 'fixture')"
                )
                await default_bind_page.route("**/themes/fixture.js", break_fixture_before_default_bind)
                await default_bind_page.route("**/themes/default.js", break_default_bind)
                await default_bind_page.goto(launch_url, wait_until="load")
                await default_bind_page.locator("#theme-startup-error").wait_for(state="visible")
                assert "selected theme and the Default theme could not start" in await default_bind_page.locator(
                    "#theme-startup-error"
                ).inner_text()
                assert await default_bind_page.locator("#theme-root").evaluate("root => root.children.length") == 0
                assert await default_bind_page.locator("#theme-style").count() == 0
                assert await default_bind_page.evaluate("sessionStorage.getItem('leg-web-theme')") == "default"
                await asyncio.sleep(0.25)
                assert len(failed_fixture_bind_requests) == 1, failed_fixture_bind_requests
                assert len(default_bind_requests) == 1, default_bind_requests
                assert not default_bind_page_errors, default_bind_page_errors

                await choose_theme(page, "fixture")
                assert await page.locator("#theme-style").get_attribute("href") == "/themes/fixture.css"
                assert await page.locator("#session-filter").count() == 0
                assert await page.locator("#transcript-search").count() == 0
                assert await page.locator("#open-transcript-search").count() == 0
                assert await page.locator("#download-transcript").count() == 0
                assert await page.locator(".tool-inspector").count() == 0

                second_page = await context.new_page()
                await second_page.goto(launch_url, wait_until="load")
                await wait_theme(second_page, "default")
                assert await second_page.locator("select[aria-label='Interface theme']").input_value() == "default"
                assert await page.evaluate("sessionStorage.getItem('leg-web-theme')") == "fixture"

                await page.locator("#session-list button.session-select[data-session-id='" + outcome_id + "']").click()
                await page.locator("#messages .transcript-turn[data-turn-index='4']").wait_for()
                await choose_theme(page, "default")
                default_outcomes = await page.locator("#messages").evaluate(
                    "root => root.innerText + ' ' + [...root.querySelectorAll('.tool-disclosure')]"
                    ".map(button => button.getAttribute('aria-label')).join(' ')"
                )
                for outcome in ("Failed", "Denied", "Interrupted", "Missing outcome"):
                    assert outcome in default_outcomes, outcome
                assert await page.locator("#messages .tool-disclosure").count() > 0

                first_group = page.locator("#messages .tool-call-group").first
                if await first_group.count():
                    await first_group.locator(".tool-group-disclosure").click()
                first_disclosure = page.locator("#messages .tool-disclosure").first
                await first_disclosure.click()
                assert await first_disclosure.get_attribute("aria-expanded") == "true"
                await page.locator("#transcript").evaluate("element => { element.scrollTop = 0; }")
                await page.locator("#transcript").dispatch_event("scroll")
                anchor_key = await page.evaluate(
                    """() => JSON.parse(sessionStorage.getItem('leg-web-reading:' +
                    sessionStorage.getItem('leg-web-current-session')) || '{}').key || null"""
                )

                await choose_theme(page, "fixture")
                fixture_outcomes = await page.locator("#messages").inner_text()
                for outcome in ("Failed", "Denied", "Interrupted", "Missing outcome"):
                    assert outcome in fixture_outcomes, outcome
                assert await page.locator("#messages .tool-summary").count() >= 5
                assert await page.locator("#messages .tool-inspector, #messages .tool-disclosure").count() == 0
                assert await page.locator(".message-copy-button, .code-copy-button, .tool-copy-button").count() == 0
                assert await page.locator("#theme-root #session-filter, #theme-root #transcript-search, "
                                          "#theme-root #download-transcript").count() == 0
                assert await page.locator("#theme-style").get_attribute("href") == "/themes/fixture.css"
                if anchor_key:
                    assert await page.evaluate(
                        "id => sessionStorage.getItem('leg-web-reading:' + sessionStorage.getItem('leg-web-current-session'))"
                        ".includes(id)",
                        anchor_key,
                    )
                await page.keyboard.press("Control+Shift+F")
                assert await page.locator("#transcript-search, #transcript-find-bar").count() == 0
                await choose_theme(page, "default")
                expanded_tool = "#messages .transcript-turn[data-turn-index='0'] .tool-disclosure[aria-expanded='true']"
                await page.locator(expanded_tool).wait_for(state="visible")
                assert await page.locator(expanded_tool).count() == 1

                await page.locator(
                    "#session-list button.session-select[data-session-id='" + chronological_id + "']"
                ).click()
                await page.wait_for_function(
                    "id => document.querySelector('#session-title')?.dataset.sessionId === id && "
                    "document.querySelector('#messages .message-user .message-content')?.textContent === 'CHRONO_SNAPSHOT_PROMPT'",
                    arg=chronological_id,
                )
                assert await page.locator("#empty-transcript").is_hidden()
                for theme_id in ("default", "fixture"):
                    await choose_theme(page, theme_id)
                    order = await page.locator(
                        "#messages .transcript-turn[data-turn-index='0']"
                    ).evaluate(
                        """turn => {
                          const order = [turn.querySelector('.message-user .message-content')?.textContent.trim()];
                          const assistant = turn.querySelector('.message-assistant');
                          for (const node of assistant.children) {
                            if (node.classList.contains('tool-round-text')) order.push(node.textContent.trim());
                            else if (node.classList.contains('tool-call-group')) {
                              order.push(node.querySelector('.tool-group-disclosure')?.textContent.trim());
                            } else if (node.classList.contains('tool-inspector')) order.push(node.dataset.toolUseId);
                            else if (node.classList.contains('tool-summary')) order.push(node.textContent.trim());
                            else if (node.classList.contains('message-content')) order.push(node.textContent.trim());
                            else if (node.classList.contains('turn-outcome')) order.push(`outcome:${node.textContent.trim()}`);
                          }
                          return order;
                        }"""
                    )
                    if theme_id == "default":
                        assert order == [
                            "CHRONO_SNAPSHOT_PROMPT",
                            "CHRONO_ROUND_A",
                            "call_fixture_tool_one",
                            "CHRONO_ROUND_B",
                            "2 tool calls",
                            "CHRONO_FINAL_REPLY_R",
                            "outcome:Succeeded",
                        ], (theme_id, order)
                        turn = page.locator("#messages .transcript-turn[data-turn-index='0']")
                        group_button = turn.locator(".tool-group-disclosure")
                        assert "call_" not in await turn.locator(".message-assistant").inner_text()
                        assert '"exit_code"' not in await turn.locator(".message-assistant").inner_text()
                        await page.set_viewport_size({"width": 1670, "height": 895})
                        assert await group_button.evaluate(
                            "button => button.getBoundingClientRect().height"
                        ) <= 32
                        await page.set_viewport_size({"width": 1280, "height": 800})
                        await group_button.focus()
                        await page.keyboard.press("Enter")
                        assert await group_button.get_attribute("aria-expanded") == "true"
                        bash_button = turn.locator(
                            '.tool-inspector[data-tool-use-id="call_fixture_tool_two"] .tool-disclosure'
                        )
                        assert "Failed" in await bash_button.get_attribute("aria-label")
                        assert "exit 7" in await bash_button.get_attribute("aria-label")
                        await bash_button.focus()
                        await page.keyboard.press("Enter")
                        details = await turn.locator(
                            '.tool-inspector[data-tool-use-id="call_fixture_tool_two"] .tool-detail-body'
                        ).inner_text()
                        assert "fixture result two" in details and "fixture stderr" in details
                        assert '"exit_code"' not in details
                    else:
                        assert order[:2] == ["CHRONO_SNAPSHOT_PROMPT", "CHRONO_ROUND_A"], (theme_id, order)
                        assert order[3] == "CHRONO_ROUND_B" and order[6:] == [
                            "CHRONO_FINAL_REPLY_R",
                            "outcome:Succeeded",
                        ], (theme_id, order)
                        assert order[2].startswith("Tool fixture-one: Completed."), (theme_id, order)
                        assert order[4].startswith("Tool bash: Failed.") and "exit 7" in order[4], (theme_id, order)
                        assert "fixture result two" in order[4] and "fixture stderr" in order[4], (theme_id, order)
                        assert '"exit_code"' not in "\n".join(order)
                        assert "call_" not in "\n".join(order)
                await choose_theme(page, "default")
                assert await page.locator(
                    "#messages .transcript-turn[data-turn-index='0'] .tool-group-disclosure"
                ).get_attribute("aria-expanded") == "true"

                # A malformed saved trail is read-only in either view.
                await page.locator("#session-list button.session-select[data-session-id='" + readonly_id + "']").click()
                await page.wait_for_function(
                    "id => { const title = document.querySelector('#session-title'); return "
                    "!document.querySelector('#conversation').hidden && title?.dataset.sessionId === id && "
                    "document.querySelector('#connection-state')?.textContent === ''; }",
                    arg=readonly_id,
                )
                await page.locator("#session-guidance").wait_for(state="visible")
                assert "recovered conversation" in (await page.locator("#session-guidance").inner_text()).lower()
                await page.locator("#session-guidance").get_by_role("button", name="Set workspace").click()
                await page.locator("#set-workspace-form").wait_for(state="visible")
                await page.locator("#recovery-workspace-input").fill(str(workspace))
                await page.locator("#set-workspace-form").get_by_role("button", name="Set workspace").click()
                await page.wait_for_function(
                    "() => document.querySelector('#session-guidance')?.textContent.includes('read-only')"
                )
                assert "read-only" in (await page.locator("#session-guidance").inner_text()).lower()
                assert await page.locator("#send").count() == 0
                await choose_theme(page, "fixture")
                assert await page.locator("#send").is_disabled()
                assert "read-only" in (await page.locator("#session-guidance").inner_text()).lower()

                # Picker, drop, and image-paste all stage the same opaque attachment contract.
                await page.locator("#new-conversation").click()
                await page.locator("#welcome").wait_for(state="visible")
                session_image = await start_session(page, workspace)
                await page.wait_for_function("document.querySelector('#connection-state')?.textContent === ''")

                async def assert_attachment(name: str) -> None:
                    item = page.locator("#attachment-list .attachment-item")
                    await item.wait_for(state="visible")
                    preview_src = await item.locator("img.attachment-preview").get_attribute("src")
                    assert preview_src and preview_src.startswith("blob:")
                    assert await item.get_by_role("button", name=f"Remove {name}").count() == 1
                    details = await item.inner_text()
                    assert name in details and "image/png" in details and "bytes" in details

                async def remove_attachment(name: str) -> None:
                    await page.get_by_role("button", name=f"Remove {name}").click()
                    await page.locator("#attachment-list .attachment-item").wait_for(state="detached")

                await page.locator("#attachment-input").set_input_files(
                    {"name": "picker.png", "mimeType": "image/png", "buffer": ONE_PIXEL_PNG}
                )
                await assert_attachment("picker.png")
                await remove_attachment("picker.png")

                await dispatch_file_drop(page, "#composer", "drop.png", "image/png", ONE_PIXEL_PNG)
                await assert_attachment("drop.png")
                await remove_attachment("drop.png")

                await page.locator("#prompt").fill("draft survives image acquisition")
                await dispatch_image_paste(page, "pasted.png", ONE_PIXEL_PNG)
                await assert_attachment("pasted.png")
                assert await page.locator("#prompt").input_value() == "draft survives image acquisition"

                text_clipboard = "ordinary text paste stays in the draft"
                await page.evaluate("text => navigator.clipboard.writeText(text)", text_clipboard)
                await page.locator("#prompt").fill("")
                await page.locator("#prompt").focus()
                await page.keyboard.press("Control+V")
                assert await page.locator("#prompt").input_value() == text_clipboard

                # An in-flight upload owns its captured session. Navigation and send stay
                # disabled until the host has returned the opaque ref.
                await remove_attachment("pasted.png")
                attachment_seen = asyncio.Event()
                attachment_release = asyncio.Event()

                async def hold_attachment_upload(route) -> None:
                    attachment_seen.set()
                    await attachment_release.wait()
                    await route.continue_()

                await page.route("**/attachments", hold_attachment_upload)
                await page.locator("#attachment-input").set_input_files(
                    {"name": "race.png", "mimeType": "image/png", "buffer": ONE_PIXEL_PNG}
                )
                await attachment_seen.wait()
                assert await page.get_by_role("button", name="Send").is_disabled()
                assert await page.locator("#new-conversation").is_disabled()
                assert await page.evaluate("sessionStorage.getItem('leg-web-current-session')") == session_image
                attachment_release.set()
                await assert_attachment("race.png")
                await page.unroute("**/attachments", hold_attachment_upload)

                image_prompt = "TRIAL-IMAGE: preserve ordered image content"
                await page.locator("#prompt").fill(image_prompt)
                await dispatch_file_drop(page, "#composer", "notes.txt", "text/plain", b"not an image")
                await page.locator("#attachment-error").wait_for(state="visible")
                assert "JPEG" in await page.locator("#attachment-error").inner_text()
                assert await page.locator("#prompt").input_value() == image_prompt
                assert await page.locator("#attachment-list .attachment-item").count() == 1

                oversized = root / "over-limit.png"
                oversized.write_bytes(b"x" * 7_500_001)
                await page.locator("#attachment-input").set_input_files(oversized)
                await page.locator("#attachment-error").wait_for(state="visible")
                assert "10 MB" in await page.locator("#attachment-error").inner_text()
                assert await page.locator("#prompt").input_value() == image_prompt
                assert await page.locator("#attachment-list .attachment-item").count() == 1

                await page.get_by_role("button", name="Send").click()
                image_turn = await asyncio.to_thread(
                    common.wait_completed_submission, authority, token, session_image, 1
                )
                await common.wait_status(page, "Succeeded")
                assert image_turn["last_submission"]["status"] == "succeeded", image_turn
                image_request = next(
                    body
                    for method, url, body in requests
                    if method == "POST" and url.endswith("/submit")
                    and body and body.get("prompt") == image_prompt
                )
                assert image_request["request_id"] == 1
                assert len(image_request["attachments"]) == 1
                assert isinstance(image_request["attachments"][0], str)
                serialized_image_request = json.dumps(image_request).encode()
                assert len(serialized_image_request) < 64 * 1024
                for forbidden in ("data", "path", "media_type", "byte_len", "sha256"):
                    assert forbidden not in image_request
                await page.locator(".message-attachment-marker").wait_for()
                marker = await page.locator(".message-attachment-marker").inner_text()
                assert "image/png" in marker and "upload-" not in marker and "sha256" not in marker
                image_status = common.fixture_status(provider_authority)
                assert image_status["scenario_requests"].get("TRIAL-IMAGE") == 1
                assert image_status["input_checks"].get("image_content_resolved") is True, image_status
                assert image_status["input_checks"].get("image_content_ordered") is True, image_status

                # Provider modality failures stay explicit and keep the turn retryable.
                unsupported_prompt = "TRIAL-IMAGE-UNSUPPORTED: show the capability error"
                await page.locator("#attachment-input").set_input_files(
                    {"name": "unsupported.png", "mimeType": "image/png", "buffer": ONE_PIXEL_PNG}
                )
                await page.locator("#prompt").fill(unsupported_prompt)
                unsupported_before = common.fixture_status(provider_authority)
                await page.get_by_role("button", name="Send").click()
                unsupported_turn = await asyncio.to_thread(
                    common.wait_completed_submission, authority, token, session_image, 2
                )
                assert unsupported_turn["last_submission"]["status"] == "failed", unsupported_turn
                await page.get_by_text("image_input_unsupported", exact=False).wait_for()
                unsupported_status = common.fixture_status(provider_authority)
                assert unsupported_status["scenario_requests"].get("TRIAL-IMAGE-UNSUPPORTED") == 1, unsupported_status
                assert unsupported_status["requests"] == unsupported_before["requests"] + 1, unsupported_status
                assert unsupported_status["input_checks"].get("image_input_unsupported_response") is True
                failed_image_turn = page.locator(".transcript-turn").last
                await failed_image_turn.locator(".message-attachment-marker").wait_for()
                assert await failed_image_turn.locator(".message-attachment-marker").count() == 1
                failed_text = await failed_image_turn.inner_text()
                assert "Remove the image or switch models explicitly." in failed_text
                await failed_image_turn.get_by_role("button", name="Retry turn").wait_for()

                # A known text-only model rejects image input locally, before the
                # provider endpoint is touched, while retaining the recorded image
                # and an explicit retry/removal action.
                capability_state_dir = root / "known-capability-state"
                capability_env = host_env.copy()
                capability_env.update(
                    {
                        "LEG_PROVIDER": "openai-responses",
                        "OPENAI_BASE_URL": provider_url,
                        "OPENAI_API_KEY": "theme-e2e-not-a-secret",
                        "LEG_MODEL": "o3-mini",
                        "LEG_MAX_RETRIES": "2",
                    }
                )
                capability_host, capability_lines = common.start_process(
                    [
                        str(web_bin), "--no-open", "--bind", "127.0.0.1:0",
                        "--state-dir", str(capability_state_dir), "--leg-bin", str(leg_bin),
                        "--supervisor-bin", str(supervisor_bin),
                    ],
                    cwd=workspace,
                    env=capability_env,
                )
                capability_launch = common.read_until(
                    capability_host, capability_lines, "Open this one-time launch URL:"
                ).split(": ", 1)[1]
                capability_authority = urlsplit(capability_launch).netloc
                capability_token = urlsplit(capability_launch).fragment
                capability_context = await browser.new_context(viewport={"width": 1280, "height": 800})
                capability_page = await capability_context.new_page()
                await capability_page.goto(capability_launch, wait_until="load")
                await wait_theme(capability_page, "default")
                capability_session = await start_session(capability_page, workspace)
                await capability_page.locator("#attachment-input").set_input_files(
                    {"name": "known-local.png", "mimeType": "image/png", "buffer": ONE_PIXEL_PNG}
                )
                # The send shortcut does nothing while the image upload is in progress.
                await capability_page.locator("#attachment-list .attachment-item").wait_for(state="visible")
                await capability_page.locator("#prompt").fill("TRIAL-IMAGE-KNOWN-LOCAL")
                provider_before_local_rejection = common.fixture_status(provider_authority)
                await common.send_with_keyboard(capability_page)
                local_failure = await asyncio.to_thread(
                    common.wait_completed_submission,
                    capability_authority,
                    capability_token,
                    capability_session,
                    1,
                )
                await common.wait_status(capability_page, "Failed")
                assert local_failure["last_submission"]["status"] == "failed", local_failure
                await capability_page.get_by_text("image_input_unsupported", exact=False).wait_for()
                provider_after_local_rejection = common.fixture_status(provider_authority)
                assert provider_after_local_rejection["requests"] == provider_before_local_rejection["requests"], (
                    provider_before_local_rejection,
                    provider_after_local_rejection,
                )
                local_failed_turn = capability_page.locator(".transcript-turn").last
                await local_failed_turn.locator(".message-attachment-marker").wait_for()
                assert "Remove the image or switch models explicitly." in await local_failed_turn.inner_text()
                await local_failed_turn.get_by_role("button", name="Retry turn").wait_for()
                await capability_context.close()
                common.stop_process(capability_host, graceful=True)
                capability_host = None

                # Recorded retry rehydrates the authoritative image bytes while an edited
                # composer draft remains independent of the retry request.
                retry_prompt = "TRIAL-IMAGE-RETRY: rehydrate the recorded image"
                await page.locator("#attachment-input").set_input_files(
                    {"name": "retry.png", "mimeType": "image/png", "buffer": ONE_PIXEL_PNG}
                )
                await page.locator("#prompt").fill(retry_prompt)
                await page.get_by_role("button", name="Send").click()
                failed_retry = await asyncio.to_thread(
                    common.wait_completed_submission, authority, token, session_image, 3
                )
                assert failed_retry["last_submission"]["status"] == "failed", failed_retry
                await page.get_by_role("button", name="Retry turn").last.wait_for(state="visible")
                edited_draft = "independently edited composer draft"
                await page.locator("#prompt").fill(edited_draft)
                await page.get_by_role("button", name="Retry turn").last.click()
                retried_image = await asyncio.to_thread(
                    common.wait_completed_submission, authority, token, session_image, 4
                )
                assert retried_image["last_submission"]["status"] == "succeeded", retried_image
                await common.wait_status(page, "Succeeded")
                assert await page.locator("#prompt").input_value() == edited_draft
                retry_status = common.fixture_status(provider_authority)
                assert retry_status["input_checks"].get("image_retry_first_attempt_failed") is True
                assert retry_status["input_checks"].get("image_content_resolved") is True

                # An image-bearing request that is lost before acceptance survives a
                # reload; Retry same send reuses the request ID and image digest.
                lost_prompt = "TRIAL-IMAGE: lost response keeps image identity"
                await page.locator("#attachment-input").set_input_files(
                    {"name": "lost.png", "mimeType": "image/png", "buffer": ONE_PIXEL_PNG}
                )
                await page.locator("#prompt").fill(lost_prompt)
                lost_request_aborted = False

                async def abort_lost_image_submit(route) -> None:
                    nonlocal lost_request_aborted
                    if not lost_request_aborted:
                        lost_request_aborted = True
                        await route.abort()
                    else:
                        await route.continue_()

                await page.route("**/submit", abort_lost_image_submit)
                await page.get_by_role("button", name="Send").click()
                await page.get_by_role("button", name="Retry same send").wait_for(state="visible")
                await page.reload(wait_until="load")
                await wait_theme(page, "fixture")
                # The button shows before the history loads, and the history then moves it.
                await page.locator("#send-error").get_by_text(
                    "The host has not accepted this send", exact=False
                ).wait_for()
                await page.get_by_role("button", name="Retry same send").click()
                recovered_image = await asyncio.to_thread(
                    common.wait_completed_submission, authority, token, session_image, 5
                )
                assert recovered_image["last_submission"]["status"] == "succeeded", recovered_image
                lost_requests = [
                    body
                    for method, url, body in requests
                    if method == "POST" and url.endswith("/submit")
                    and body and body.get("prompt") == lost_prompt
                ]
                assert [body["request_id"] for body in lost_requests] == [5, 5], lost_requests
                assert lost_requests[0]["attachments"] == lost_requests[1]["attachments"]
                await page.unroute("**/submit", abort_lost_image_submit)

                # Exercise independent first-send warnings and exact/IME-safe drafts in each theme.
                await page.locator("#new-conversation").click()
                await page.locator("#welcome").wait_for(state="visible")
                session_fixture = await start_session(page, workspace)
                assert await page.locator("#workspace-warning").is_visible()
                exact_prompt = "TRIAL-CHINESE: first line\n第二行 Ω"
                await page.locator("#prompt").fill(exact_prompt)
                await page.locator("#prompt").evaluate(
                    """element => {
                      element.dispatchEvent(new CompositionEvent('compositionstart', {bubbles:true}));
                      element.dispatchEvent(new KeyboardEvent('keydown', {key:'Enter', ctrlKey:true, bubbles:true}));
                      element.dispatchEvent(new CompositionEvent('compositionend', {bubbles:true}));
                    }"""
                )
                assert (await asyncio.to_thread(common.host_snapshot, authority, token, session_fixture))["high_water"] == 0
                assert await page.locator("#send").is_enabled()
                await page.get_by_role("button", name="Send").click()
                fixture_turn = await asyncio.to_thread(
                    common.wait_completed_submission, authority, token, session_fixture, 1
                )
                assert fixture_turn["session"]["turns"][0]["prompt"] == exact_prompt, fixture_turn
                await common.wait_status(page, "Succeeded")
                await page.locator("#workspace-warning").wait_for(state="hidden")
                session_fixture = await page.evaluate(
                    "sessionStorage.getItem('leg-web-current-session')"
                )
                assert await page.locator(".message-copy-button, .code-copy-button").count() == 0

                # Stop remains explicit after a theme switch during a live turn.
                await page.locator("select[aria-label='Interface theme']").select_option("default")
                await wait_theme(page, "default")
                session_default = await page.evaluate("sessionStorage.getItem('leg-web-current-session')")
                assert session_default == session_fixture
                await page.locator("#workspace-warning").wait_for(state="hidden")

                # The host accepts this request, then the browser loses its receipt.
                # Keep an image in the accepted request so reload/replay also proves
                # that the active run's staged bytes remain leased.
                accepted_image_prompt = "TRIAL-WORKING: live image turn across reload"
                await page.locator("#attachment-input").set_input_files(
                    {"name": "working.png", "mimeType": "image/png", "buffer": ONE_PIXEL_PNG}
                )
                await page.locator("#attachment-list .attachment-item").wait_for(state="visible")
                await page.locator("#prompt").fill(accepted_image_prompt)

                # Hold snapshots so both theme directions preserve an unresolved send.
                accepted_response_dropped = False
                snapshot_gate = asyncio.Event()
                snapshot_intercepted = asyncio.Event()

                async def hold_snapshot(route) -> None:
                    snapshot_intercepted.set()
                    await snapshot_gate.wait()
                    await route.continue_()

                await page.route("**/snapshot", hold_snapshot)

                async def drop_accepted_response(route) -> None:
                    nonlocal accepted_response_dropped
                    response = await route.fetch()
                    assert response.status == 202
                    receipt = await response.json()
                    assert receipt["status"] in {"accepted", "running"}, receipt
                    accepted_response_dropped = True
                    await route.abort()

                await page.route("**/submit", drop_accepted_response)
                await common.send_with_keyboard(page)
                working_bubble = page.locator("#messages .message-assistant .message-content").last
                await working_bubble.get_by_text("Working…", exact=True).wait_for()
                assert await working_bubble.inner_text() == "Working…"
                working_request = await asyncio.to_thread(
                    common.wait_until,
                    lambda: next(
                        (
                            int(request)
                            for request, state in common.fixture_status(provider_authority)["pause_gates"].items()
                            if state == "held"
                        ),
                        None,
                    ),
                    "TRIAL-WORKING provider gate",
                )
                await snapshot_intercepted.wait()
                assert accepted_response_dropped
                accepted_image_request = next(
                    body
                    for method, url, body in requests
                    if method == "POST" and url.endswith("/submit")
                    and body and body.get("prompt") == accepted_image_prompt
                )
                assert accepted_image_request["request_id"] == 2
                assert len(accepted_image_request["attachments"]) == 1
                draft = "Draft kept during run\nsecond line Ω"
                await page.locator("#prompt").fill(draft)
                assert await page.locator("#send").count() == 0
                assert await page.locator("#stop-turn").is_visible()
                before_active_actions = {
                    "submit": len([item for item in requests if item[1].endswith("/submit")]),
                    "stop": len([item for item in requests if item[1].endswith("/stop")]),
                }
                await common.send_with_keyboard(page, wait_ready=False)
                assert await page.locator("#prompt").input_value() == draft
                assert len([item for item in requests if item[1].endswith("/submit")]) == before_active_actions["submit"]
                await choose_theme(page, "fixture", wait_for_session=False)
                await page.wait_for_function(
                    "draft => document.querySelector('#prompt')?.value === draft",
                    arg=draft,
                )
                assert await page.locator("#prompt").input_value() == draft
                assert await page.evaluate("sessionStorage.getItem('leg-web-current-session')") == session_fixture
                assert len([item for item in requests if item[1].endswith("/submit")]) == before_active_actions["submit"]
                assert len([item for item in requests if item[1].endswith("/stop")]) == before_active_actions["stop"]
                await choose_theme(page, "default", wait_for_session=False)
                await page.wait_for_function(
                    "draft => document.querySelector('#prompt')?.value === draft",
                    arg=draft,
                )
                assert await page.locator("#prompt").input_value() == draft
                assert await page.evaluate("sessionStorage.getItem('leg-web-current-session')") == session_fixture
                assert len([item for item in requests if item[1].endswith("/submit")]) == before_active_actions["submit"]
                assert len([item for item in requests if item[1].endswith("/stop")]) == before_active_actions["stop"]

                # The accepted response was lost. Reload while reconciliation is
                # held, then explicitly replay the exact request body. The host
                # must return the existing running receipt without starting a
                # second provider/native turn.
                await page.reload(wait_until="domcontentloaded")
                snapshot_gate.set()
                await page.unroute("**/snapshot", hold_snapshot)
                await page.unroute("**/submit", drop_accepted_response)
                await wait_theme(page, "default")
                await common.wait_status(page, "Running")
                duplicate = await page.evaluate(
                    """async ({sessionId, body}) => {
                      const response = await fetch(
                        `/api/sessions/${encodeURIComponent(sessionId)}/submit`,
                        {
                          method: 'POST',
                          headers: {
                            'Authorization': `Bearer ${sessionStorage.getItem('leg-web-launch-token')}`,
                            'Content-Type': 'application/json',
                          },
                          body: JSON.stringify(body),
                        },
                      );
                      return {status: response.status, body: await response.json()};
                    }""",
                    {"sessionId": session_fixture, "body": accepted_image_request},
                )
                assert duplicate["status"] == 200, duplicate
                assert duplicate["body"]["duplicate"] is True, duplicate
                assert duplicate["body"]["request_id"] == accepted_image_request["request_id"]
                replayed_requests = [
                    body
                    for method, url, body in requests
                    if method == "POST" and url.endswith("/submit")
                    and body and body.get("prompt") == accepted_image_prompt
                ]
                assert [body["request_id"] for body in replayed_requests] == [2, 2], replayed_requests
                assert replayed_requests[0]["attachments"] == replayed_requests[1]["attachments"]
                assert await asyncio.to_thread(
                    common.api_status,
                    provider_authority,
                    "POST",
                    f"/__trial/release?request={working_request}",
                    {},
                ) == 200
                await page.get_by_text("The first live text is visible", exact=False).wait_for()
                await common.wait_status(page, "Running")
                working_status = common.fixture_status(provider_authority)
                assert working_status["scenario_requests"].get("TRIAL-WORKING") == 1, working_status
                assert await page.locator("#stop-turn").is_visible()
                assert await page.locator("#send").count() == 0
                assert await page.get_by_text("The first live text is visible", exact=False).count() == 1
                await choose_theme(page, "fixture")
                assert await page.locator("#prompt").input_value() == draft
                assert await page.evaluate("sessionStorage.getItem('leg-web-current-session')") == session_fixture
                assert await page.locator("#stop-turn").is_visible()
                assert await page.locator("#stop-turn").is_enabled()
                assert await page.get_by_role("button", name="Send").is_disabled()
                assert await page.get_by_text("The first live text is visible", exact=False).count() == 1
                # The explicit replay above is the only additional submit.
                assert len([item for item in requests if item[1].endswith("/submit")]) == before_active_actions["submit"] + 1
                assert len([item for item in requests if item[1].endswith("/stop")]) == before_active_actions["stop"]
                assert await page.locator("#stop-turn").is_enabled()
                before_stop = len([item for item in requests if item[1].endswith("/stop")])
                await page.get_by_role("button", name="Stop").click()
                stopped = await asyncio.to_thread(
                    common.wait_completed_submission, authority, token, session_fixture, 2
                )
                await common.wait_status(page, "Interrupted")
                assert stopped["last_submission"]["status"] == "stopped", stopped
                assert len([item for item in requests if item[1].endswith("/stop")]) == before_stop + 1
                await choose_theme(page, "default")
                await common.wait_status(page, "Interrupted")

                # A snapshot proves this send was not accepted; retry stays explicit and uses the same ID.
                submission_ids: list[int] = []
                page.on(
                    "request",
                    lambda request: submission_ids.append(request.post_data_json["request_id"])
                    if request.method == "POST" and request.url.endswith("/submit") else None,
                )
                aborted = False

                async def abort_first_send(route) -> None:
                    nonlocal aborted
                    if not aborted:
                        aborted = True
                        await route.abort()
                    else:
                        await route.continue_()

                await page.route("**/submit", abort_first_send)
                retry_prompt = "TRIAL-CONTINUE: explicit same-send retry after switch"
                await page.locator("#prompt").fill(retry_prompt)
                await common.send_with_keyboard(page)
                await page.get_by_role("button", name="Retry same send").wait_for(state="visible")
                before_pending_switch = len(submission_ids)
                await choose_theme(page, "fixture")
                assert await page.get_by_role("button", name="Retry same send").is_visible()
                assert len(submission_ids) == before_pending_switch
                await page.unroute("**/submit", abort_first_send)
                await page.get_by_role("button", name="Retry same send").click()
                retried = await asyncio.to_thread(
                    common.wait_completed_submission, authority, token, session_fixture, 3
                )
                await common.wait_status(page, "Succeeded")
                assert submission_ids[-2:] == [3, 3], submission_ids
                assert retried["last_submission"]["request_id"] == 3
                assert retried["session"]["turns"][-1]["prompt"] == retry_prompt

                # Failed, capped, and hostile Markdown outcomes remain legible and safe.
                await page.locator("#prompt").fill("TRIAL-AUTH: show a failed run")
                await page.get_by_role("button", name="Send").click()
                failed = await asyncio.to_thread(
                    common.wait_completed_submission, authority, token, session_fixture, 4
                )
                await common.wait_status(page, "Failed")
                assert failed["last_submission"]["status"] == "failed"
                await choose_theme(page, "default")
                await common.wait_status(page, "Failed")

                await page.locator("#prompt").fill("TRIAL-CAP: show a capped run")
                await common.send_with_keyboard(page)
                capped = await asyncio.to_thread(
                    common.wait_completed_submission, authority, token, session_fixture, 5
                )
                await common.wait_status(page, "Capped")
                assert capped["last_submission"]["outcome"]["capped"] is True
                assert "Output capped by Leg" in await page.locator(".turn-warning").last.inner_text()
                await choose_theme(page, "fixture")
                await common.wait_status(page, "Capped")
                assert "Output capped by Leg" in await page.locator(".turn-warning").last.inner_text()

                await page.locator("#prompt").fill("TRIAL-UNTRUSTED-MARKDOWN: render unsafe tool output safely")
                await page.get_by_role("button", name="Send").click()
                await asyncio.to_thread(
                    common.wait_completed_submission, authority, token, session_fixture, 6
                )
                await common.wait_status(page, "Succeeded")
                rendered = await page.locator("#messages").inner_text()
                assert "window.__legXss = true" in rendered
                assert await page.locator("#messages script, #messages img, #messages iframe").count() == 0
                assert await page.locator("#messages a[href^='javascript:'], #messages a[href^='data:']").count() == 0
                assert await page.evaluate("window.__legXss") is None
                assert not page_errors, page_errors
                print(
                    f"theme composition, selection recovery, and shared behavior passed: "
                    f"{browser_name.capitalize()}={browser.version}, platform={common.platform.platform()}"
                )
                for extra_context in extra_contexts:
                    await extra_context.close()
                await second_page.close()
                await page.close()
                await context.close()
                if not persistent_context:
                    await browser.close()
        finally:
            common.stop_process(capability_host, graceful=True)
            common.stop_process(host, graceful=True)
            common.stop_process(provider, graceful=False)


async def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", choices=("chromium", "firefox"), required=True)
    parser.add_argument("web_bin", type=Path)
    parser.add_argument("leg_bin", type=Path)
    parser.add_argument("supervisor_bin", type=Path)
    args = parser.parse_args()
    os.environ["LEG_CONTEXT_WINDOW_TOKENS"] = "200000"
    os.environ.pop("LEG_CONTEXT_RESERVE_TOKENS", None)
    os.environ.pop("LEG_CONTEXT_KEEP_RECENT_TOKENS", None)
    await run(*(path.resolve() for path in (args.web_bin, args.leg_bin, args.supervisor_bin)), args.browser)
    return 0


if __name__ == "__main__":
    raise SystemExit(asyncio.run(main()))
