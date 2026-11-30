local th = require("@maki/test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local has = helpers.has

case("bash_all_sections", function()
  local src = [==[
#!/bin/bash

MAX_RETRIES=5
LOG_DIR="/var/log"

my_func() {
    echo "hello"
}

function process() {
    echo "processing"
}
]==]
  local out = idx(src, "bash")
  has(out, {
    "consts:",
    "MAX_RETRIES = 5",
    "LOG_DIR",
    "fns:",
    "my_func()",
    "process()",
  })
end)

case("bash_appended_and_empty_assignments", function()
  local src = 'FLAGS+=("--verbose")\nEMPTY=\n'
  th.eq(idx(src, "bash"), 'consts:\n  FLAGS += ("--verbose") [1]\n  EMPTY [2]\n')
end)
