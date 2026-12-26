#!/usr/bin/env -S uv run --quiet --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["modal>=1.6.4,<2"]
# ///
"""offload's Modal backend: kubectl-like verbs over the Modal SDK. Written to the cache dir by offload."""

import argparse
import asyncio
import sys

import modal
from modal.exception import NotFoundError

BASES = "offload-bases"


async def doctor(a):
    await modal.App.lookup.aio(a.app, create_if_missing=False, environment_name=a.env)
    return 0


async def create(a):
    app = await modal.App.lookup.aio(a.app, create_if_missing=True, environment_name=a.env)

    async def start(image):
        sb = await modal.Sandbox.create.aio(
            "sleep", "infinity", app=app, name=a.name, image=image, runtime="vm",
            cpu=(a.cpu, max(a.cpu, float(a.cargo_jobs))), memory=(a.memory_mib, a.memory_mib), timeout=a.timeout,
            idle_timeout=600, env={"CARGO_BUILD_JOBS": str(a.cargo_jobs), "OFFLOAD_WORKDIR": a.workdir},
        )
        try:
            p = await sb.exec.aio("true")
            await p.wait.aio()
        except BaseException:
            await sb.terminate.aio(wait=True)
            raise
        return sb

    named = modal.Image.from_name(a.image, environment_name=a.env)
    if a.base:
        try:
            sb = await start(modal.Image.from_id(a.base))
        except NotFoundError:
            print(f"offload: the base {a.base} is gone; starting from {a.image}", file=sys.stderr)
            sb = await start(named)
    else:
        sb = await start(named)
    print(sb.object_id)
    return 0


async def exec_(a):
    sb = await modal.Sandbox.from_id.aio(a.id)
    p = await sb.exec.aio(*a.args, text=False)

    async def feed():
        if a.i:
            loop = asyncio.get_running_loop()
            while chunk := await loop.run_in_executor(None, sys.stdin.buffer.read1, 1 << 20):
                p.stdin.write(chunk)
                await p.stdin.drain.aio()
        p.stdin.write_eof()
        await p.stdin.drain.aio()

    async def pump(src, dst):
        async for chunk in src:
            dst.write(chunk)
            dst.flush()

    await asyncio.gather(feed(), pump(p.stdout, sys.stdout.buffer), pump(p.stderr, sys.stderr.buffer))
    await p.wait.aio()
    code = p.returncode
    code = 128 - code if code < 0 else code
    if code:
        print(f"command terminated with exit code {code}", file=sys.stderr)
    return min(code, 255)


async def terminate(a):
    try:
        sb = await modal.Sandbox.from_name.aio(a.app, a.name, environment_name=a.env)
    except NotFoundError:
        return 0
    await sb.terminate.aio()
    return 0


async def terminate_id(a):
    sb = await modal.Sandbox.from_id.aio(a.id)
    await sb.terminate.aio(wait=True)
    return 0


async def snapshot(a):
    sb = await modal.Sandbox.from_id.aio(a.id)
    image = await sb.snapshot_filesystem.aio(timeout=600, ttl=30 * 86400)
    print(image.object_id)
    return 0


async def base_get(a):
    try:
        d = await modal.Dict.from_name(BASES, environment_name=a.env).hydrate.aio()
    except NotFoundError:
        return 0
    found = await asyncio.gather(*(d.get.aio(f"{a.repo}:{s}") for s in a.shas))
    for sha, image in zip(a.shas, found):
        if image:
            print(f"{sha} {image}")
            break
    return 0


async def base_put(a):
    d = modal.Dict.from_name(BASES, environment_name=a.env, create_if_missing=True)
    await d.put.aio(f"{a.repo}:{a.sha}", a.image)
    return 0


def main():
    p = argparse.ArgumentParser(prog="offload-modal")
    p.add_argument("--app", required=True)
    p.add_argument("--env")
    sub = p.add_subparsers(dest="verb", required=True)
    sub.add_parser("doctor")
    c = sub.add_parser("create")
    c.add_argument("--name", required=True)
    c.add_argument("--image", required=True)
    c.add_argument("--workdir", required=True)
    c.add_argument("--cpu", type=float, required=True)
    c.add_argument("--memory-mib", type=int, required=True)
    c.add_argument("--cargo-jobs", type=int, required=True)
    c.add_argument("--timeout", type=int, required=True)
    c.add_argument("--base")
    e = sub.add_parser("exec")
    e.add_argument("-i", action="store_true")
    e.add_argument("id")
    e.add_argument("args", nargs=argparse.REMAINDER)
    sub.add_parser("terminate").add_argument("name")
    sub.add_parser("terminate-id").add_argument("id")
    sub.add_parser("snapshot").add_argument("id")
    g = sub.add_parser("base-get")
    g.add_argument("repo")
    g.add_argument("shas", nargs="+")
    u = sub.add_parser("base-put")
    u.add_argument("repo")
    u.add_argument("sha")
    u.add_argument("image")
    a = p.parse_args()
    if a.verb == "exec" and a.args[:1] == ["--"]:
        a.args = a.args[1:]
    verbs = {"doctor": doctor, "create": create, "exec": exec_, "terminate": terminate, "terminate-id": terminate_id,
             "snapshot": snapshot, "base-get": base_get, "base-put": base_put}
    try:
        sys.exit(asyncio.run(verbs[a.verb](a)))
    except KeyboardInterrupt:
        sys.exit(130)
    except Exception as err:
        print(f"offload-modal: {type(err).__name__}: {err}", file=sys.stderr)
        sys.exit(1)


main()
