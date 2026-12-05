# SPDX-License-Identifier: GPL-2.0-only
# git on a local repository: init, add, commit, log, diff, branch, merge.
export GIT_AUTHOR_NAME=Jako GIT_AUTHOR_EMAIL=jako@example.org
export GIT_COMMITTER_NAME=Jako GIT_COMMITTER_EMAIL=jako@example.org
export GIT_AUTHOR_DATE='2026-12-05T12:00:00Z' GIT_COMMITTER_DATE='2026-12-05T12:00:00Z'
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
git init -q --template= -b main repo
cd repo || exit 1
printf 'hello\n' > a.txt
mkdir -p src
printf 'fn main() {}\n' > src/main.rs
git add .
git status --short
git commit -q -m 'first commit'
git log --oneline
printf 'hello again\n' >> a.txt
git diff --stat
git commit -q -am 'second commit'
git checkout -q -b topic
printf 'topic\n' > t.txt
git add t.txt
git commit -q -m 'topic work'
git checkout -q main
git merge -q --no-edit topic
git log --oneline --graph
git rev-parse HEAD
git cat-file -p 'HEAD^{tree}'
git show --stat HEAD~1 | tail -3
git status --short
echo "git status: $?"
