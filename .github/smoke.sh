#!/bin/sh
set -eu

binary=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
mkdir -p "$root/config/lua" "$root/project"
export MOONTACK_CONFIG="$root/config" MOONTACK_DATA="$root/data"

cat > "$root/config/init.lua" <<'LUA'
require("check").setup()
LUA
cat > "$root/config/lua/check.lua" <<'LUA'
local M = {}

function M.setup()
  agent.command("check", "Check the sandbox", function()
    fs.write("made", "from lua")
    local result = sh([[
      cat made; echo
      cat ../outside || echo file-blocked
      curl -sS -m 10 https://github.com -o page || echo network-blocked
      echo written > by-shell
    ]])

    return result.stdout
  end)
end

return M
LUA
echo outside-secret > "$root/outside"
cd "$root/project"

"$binary" --version

if "$binary" -p "/check" > refused 2>&1 && ! grep -q "nobody can answer" refused; then
  cat refused
  echo "a command ran without permission" >&2
  exit 1
fi
test ! -e by-shell

"$binary" --answer=allow -p "/check" > allowed 2>&1 || { cat allowed; exit 1; }
cat allowed
grep -q "from lua" allowed
grep -q file-blocked allowed
grep -q network-blocked allowed
if grep -q outside-secret allowed; then
  echo "the sandbox let a command read outside the project" >&2
  exit 1
fi
test "$(cat by-shell)" = written
test ! -e page
echo "package works"
