local th = require("maki.test_helpers")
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
    "MAX_RETRIES=5 [3]",
    "LOG_DIR",
    "fns:",
    "my_func [6-8]",
    "process [10-12]",
  })
end)

case("bash_declarations_inside_a_body_are_not_listed", function()
  local src = [==[
EMPTY=
lower=1
outer() {
    LOCAL_IN_FN=1
    inner() { echo; }
}
]==]
  local out = idx(src, "bash")
  has(out, { "EMPTY= [1]", "outer [3-6]" })
  helpers.lacks(out, { "lower", "LOCAL_IN_FN", "inner" })
end)
