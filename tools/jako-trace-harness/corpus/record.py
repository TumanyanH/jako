# SPDX-License-Identifier: GPL-2.0-only
"""Records the M4 learner fixture corpus with jako-trace-harness.

Builds a synthetic, seeded workspace (a linked markdown notes collection,
a small C project under git, and an empty $HOME), then records scripted
sessions of four real programs:

  nvim   editor: opens a note, then follows links; one input trigger per jump
  shell  file browsing in sh with coreutils (ls, cat, stat, head, grep, wc)
  make   incremental builds of the C project after random source edits
  git    status / diff / log / show over the same project

Sessions run with HOME pointing into the workspace, so no real dotfiles
are read. Paths are scrubbed by the harness: the workspace becomes /work
and its HOME /home/user. Input triggers are marked by
stat("/jako-trigger/input/<code>").

Usage (from the repository root):
  cargo build -p jako-trace-harness
  python3 tools/jako-trace-harness/corpus/record.py \\
      --work /tmp/jako-corpus --out crates/jako-learner/fixtures
"""

import argparse
import os
import random
import shutil
import subprocess
import sys

TOPICS = [
    "kernel", "scheduler", "memory", "paging", "cow", "wasm", "fuel", "syscalls",
    "capabilities", "handles", "initramfs", "ustar", "learner", "markov", "decay",
    "templates", "episodes", "speculation", "rollback", "validation", "readset",
    "prefetch", "memoization", "slices", "analyzer", "cfg", "effects", "threats",
    "sidechannels", "domains", "budget", "power", "thermal", "governor", "undo",
    "snapshots", "checkpoints", "compositor", "input", "triggers",
]
DATES = [f"2026-11-{d:02d}" for d in range(10, 30)]
INPUT_OPEN = 1
INPUT_BROWSE = 2
INPUT_GIT = 3
PAUSE = 0.6  # longer than the learner's 500 ms idle gap


def zipf_choice(rng, items, s=1.2):
    weights = [1.0 / (i + 1) ** s for i in range(len(items))]
    return rng.choices(items, weights=weights)[0]


def make_workspace(ws, rng):
    if os.path.exists(ws):
        shutil.rmtree(ws)
    notes = os.path.join(ws, "notes")
    os.makedirs(os.path.join(notes, "journal"))
    os.makedirs(os.path.join(ws, "home"))
    os.makedirs(os.path.join(ws, "scripts"))
    links = {}
    names = [f"{a}-{b}" for a, b in zip(TOPICS, TOPICS[1:] + TOPICS[:1])]
    for i, name in enumerate(names):
        others = [n for n in names if n != name]
        links[name] = rng.sample(others, 2 + rng.randrange(4))
        body = [f"# {name}\n"]
        body += [f"See [[{l}]].\n" for l in links[name]]
        body += [f"Line {k} about {name}.\n" for k in range(5 + i % 30)]
        with open(os.path.join(notes, name + ".md"), "w") as f:
            f.writelines(body)
    for d in DATES:
        day_links = rng.sample(names, 3)
        links["journal/" + d] = day_links
        with open(os.path.join(notes, "journal", d + ".md"), "w") as f:
            f.write(f"# {d}\n" + "".join(f"- [[{l}]]\n" for l in day_links))
    hubs = names[:10]
    links["index"] = hubs
    with open(os.path.join(notes, "index.md"), "w") as f:
        f.write("# index\n" + "".join(f"- [[{h}]]\n" for h in hubs))

    proj = os.path.join(ws, "proj")
    os.makedirs(os.path.join(proj, "src"))
    os.makedirs(os.path.join(proj, "include"))
    mods = TOPICS[:12]
    with open(os.path.join(proj, "include", "common.h"), "w") as f:
        f.write("#pragma once\n" + "".join(f"int {m}_run(int);\n" for m in mods))
    for i, m in enumerate(mods):
        with open(os.path.join(proj, "src", m + ".c"), "w") as f:
            f.write(f'#include "common.h"\nint {m}_run(int x) {{ return x * {i + 2}; }}\n')
    with open(os.path.join(proj, "src", "main.c"), "w") as f:
        f.write('#include <stdio.h>\n#include "common.h"\nint main(void) { int x = 1;\n')
        f.write("".join(f"  x = {m}_run(x);\n" for m in mods))
        f.write('  printf("%d\\n", x); return 0; }\n')
    objs = " ".join(f"build/{m}.o" for m in mods + ["main"])
    with open(os.path.join(proj, "Makefile"), "w") as f:
        f.write(
            "CFLAGS = -O1 -Iinclude\n"
            f"OBJS = {objs}\n"
            "app: $(OBJS)\n\tcc -o $@ $(OBJS)\n"
            "build/%.o: src/%.c include/common.h | build\n\tcc $(CFLAGS) -c -o $@ $<\n"
            "build:\n\tmkdir -p build\n"
            "clean:\n\trm -rf build app\n"
        )
    with open(os.path.join(proj, ".gitignore"), "w") as f:
        f.write("build/\napp\n")
    return names, links, mods


def env_for(ws):
    env = {
        "HOME": os.path.join(ws, "home"),
        "PATH": "/usr/local/bin:/usr/bin:/bin",
        "LANG": "C.UTF-8",
        "TERM": "dumb",
        "USER": "user",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_AUTHOR_NAME": "Jako Corpus",
        "GIT_AUTHOR_EMAIL": "corpus@jako.invalid",
        "GIT_COMMITTER_NAME": "Jako Corpus",
        "GIT_COMMITTER_EMAIL": "corpus@jako.invalid",
        "GIT_AUTHOR_DATE": "2026-11-29T12:00:00Z",
        "GIT_COMMITTER_DATE": "2026-11-29T12:00:00Z",
    }
    return env


# Seconds one traced command may take before the recording is abandoned.
SESSION_TIMEOUT = 120


def run(cmd, cwd, env, check=True):
    return subprocess.run(cmd, cwd=cwd, env=env, check=check,
                          stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                          stderr=subprocess.DEVNULL, timeout=SESSION_TIMEOUT)


def record(args, app, cmd, cwd, env):
    out = os.path.join(args.out, app + ".trace")
    real_home = os.environ.get("HOME", "")
    harness_env = dict(env)
    # The harness scrubs the *real* $HOME too; pass it through separately.
    harness_env["HOME"] = env["HOME"]
    full = [
        args.harness, "record", "--app", app, "--out", out, "--append",
        "--scrub", f"{os.path.join(args.work, 'home')}=/home/user",
        "--scrub", f"{args.work}=/work",
    ]
    if real_home:
        full += ["--scrub", f"{real_home}=/home/user"]
    full += ["--"] + cmd
    # stdin is /dev/null: run from a terminal, a traced program that reads
    # stdin would otherwise wait for keyboard input forever.
    try:
        r = subprocess.run(full, cwd=cwd, env=harness_env, stdin=subprocess.DEVNULL,
                           stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
                           timeout=SESSION_TIMEOUT)
    except subprocess.TimeoutExpired:
        sys.exit(f"recording {app} timed out after {SESSION_TIMEOUT} s: {' '.join(cmd)}")
    if r.returncode != 0:
        sys.exit(f"recording {app} failed: {r.stderr.strip()}")


def nvim_sessions(args, rng, names, links, env):
    script = os.path.join(args.work, "scripts", "session.lua")
    for _ in range(args.sessions):
        start = "index" if rng.random() < 0.6 else "journal/" + zipf_choice(rng, DATES[::-1])
        path = [start]
        for _ in range(3 + rng.randrange(4)):
            path.append(zipf_choice(rng, links[path[-1]]))
        lua = ["local function trigger(n) vim.uv.fs_stat('/jako-trigger/input/' .. n) end"]
        lua.append(f"vim.cmd('edit notes/{path[0]}.md')")
        lua.append(f"vim.wait({int(PAUSE * 1000)})")
        for p in path[1:]:
            lua.append(f"trigger({INPUT_OPEN})")
            lua.append(f"vim.cmd('edit notes/{p}.md')")
            lua.append("vim.cmd('normal! G')")
            lua.append(f"vim.wait({int(PAUSE * 1000)})")
        lua.append("vim.cmd('qa!')")
        with open(script, "w") as f:
            f.write("\n".join(lua) + "\n")
        record(args, "nvim", ["nvim", "--clean", "-n", "--headless", "-S", script],
               args.work, env)


def shell_sessions(args, rng, names, env):
    script = os.path.join(args.work, "scripts", "browse.sh")
    routine = ["ls -la notes", "ls notes/journal", "cat notes/index.md"]
    for _ in range(args.sessions):
        acts = list(routine) if rng.random() < 0.7 else []
        for _ in range(2 + rng.randrange(4)):
            n = zipf_choice(rng, names)
            d = zipf_choice(rng, DATES[::-1])
            acts.append(rng.choice([
                f"cat notes/{n}.md",
                f"stat notes/{n}.md",
                f"head -5 notes/journal/{d}.md",
                f"grep -l {n.split('-')[0]} notes/*.md",
                "wc -l notes/*.md",
                "ls -la notes/journal",
            ]))
        lines = ["#!/bin/sh", "cd \"$(dirname \"$0\")/..\""]
        for i, a in enumerate(acts):
            if i:
                lines.append(f"stat /jako-trigger/input/{INPUT_BROWSE} 2>/dev/null")
            lines.append(f"{a} >/dev/null")
            lines.append(f"sleep {PAUSE}")
        with open(script, "w") as f:
            f.write("\n".join(lines) + "\n")
        record(args, "shell", ["sh", script], args.work, env)


def make_sessions(args, rng, mods, env):
    proj = os.path.join(args.work, "proj")
    run(["make", "clean"], proj, env)
    for s in range(args.sessions):
        if s > 0:
            for m in rng.sample(mods, rng.randrange(4)):
                src = os.path.join(proj, "src", m + ".c")
                with open(src, "a") as f:
                    f.write(f"/* edit {s} */\n")
            if rng.random() < 0.15:
                os.utime(os.path.join(proj, "include", "common.h"))
        record(args, "make", ["make", "-j1"], proj, env)


def git_sessions(args, rng, mods, env):
    proj = os.path.join(args.work, "proj")
    run(["git", "init", "-q", "-b", "main"], proj, env)
    run(["git", "add", "-A"], proj, env)
    run(["git", "commit", "-q", "-m", "initial"], proj, env)
    script = os.path.join(args.work, "scripts", "git.sh")
    for s in range(args.sessions):
        for m in rng.sample(mods, rng.randrange(3)):
            with open(os.path.join(proj, "src", m + ".c"), "a") as f:
                f.write(f"/* change {s} */\n")
        if s % 4 == 3:
            run(["git", "commit", "-q", "-am", f"change {s}"], proj, env)
        acts = ["git status --short"]
        acts += rng.sample(["git diff", "git diff --stat", "git log --oneline -10",
                            "git show --stat HEAD", "git branch -a"], 2 + rng.randrange(2))
        lines = ["#!/bin/sh"]
        for i, a in enumerate(acts):
            if i:
                lines.append(f"stat /jako-trigger/input/{INPUT_GIT} 2>/dev/null")
            lines.append(f"{a} >/dev/null")
            lines.append(f"sleep {PAUSE}")
        with open(script, "w") as f:
            f.write("\n".join(lines) + "\n")
        record(args, "git", ["sh", script], proj, env)


def main():
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--harness", default="target/debug/jako-trace-harness")
    p.add_argument("--work", required=True, help="scratch directory (deleted first)")
    p.add_argument("--out", required=True, help="fixture directory")
    p.add_argument("--seed", type=int, default=4)
    p.add_argument("--apps", default="nvim,shell,make,git")
    p.add_argument("--sessions", type=int, default=24)
    args = p.parse_args()
    args.harness = os.path.abspath(args.harness)
    args.work = os.path.abspath(args.work)
    args.out = os.path.abspath(args.out)
    os.makedirs(args.out, exist_ok=True)

    rng = random.Random(args.seed)
    names, links, mods = make_workspace(args.work, rng)
    env = env_for(args.work)
    apps = args.apps.split(",")
    for app in apps:
        out = os.path.join(args.out, app + ".trace")
        if os.path.exists(out):
            os.remove(out)
    if "nvim" in apps:
        nvim_sessions(args, random.Random(args.seed + 1), names, links, env)
    if "shell" in apps:
        shell_sessions(args, random.Random(args.seed + 2), names, env)
    if "make" in apps:
        make_sessions(args, random.Random(args.seed + 3), mods, env)
    if "git" in apps:
        git_sessions(args, random.Random(args.seed + 4), mods, env)


if __name__ == "__main__":
    main()
