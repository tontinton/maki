local th = require("maki.test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local idx_with_meta = helpers.idx_with_meta
local has = helpers.has

case("python_all_sections", function()
  local src = [==["""Module docstring."""

import os
from typing import Optional

MAX_RETRIES = 3
MY_VAR: int = 10

@dataclass
class MyClass:
    x: int = 0

class AuthService:
    def __init__(self, secret: str):
        self.secret = secret
    @staticmethod
    def validate(token: str) -> bool:
        return True

def process(data: list) -> dict:
    return {}
]==]
  local out = idx(src, "python")
  has(out, {
    "module doc:",
    "imports:",
    "os",
    "typing.Optional",
    "consts:",
    "MAX_RETRIES",
    "MY_VAR = 10",
    "classes:",
    "MyClass [9-11]",
    "@staticmethod",
    "AuthService",
    "__init__(self, secret: str)",
    "validate(token: str) -> bool",
    "fns:",
    "process(data: list) -> dict",
  })
end)

case("python_class_methods_have_ranged_meta", function()
  local src = [==[class Repo:
    def connect(self, url: str) -> None:
        pass
    def fetch(self, id: int) -> dict:
        return {}
    def close(self) -> None:
        pass
]==]
  local text, meta = idx_with_meta(src, "python")
  helpers.assert_ranged_meta(text, meta, { "connect(", "fetch(", "close(" })
end)

case("python_decorators_share_the_method_line", function()
  local src = "class Server:\n    @property\n    def port(self) -> int:\n        return 1\n"
  has(idx(src, "python"), { "@property port(self) -> int [2-4]" })
end)

case("python_type_parameters_touch_the_name_and_the_parameters", function()
  local src = "def generic[T](x: T) -> T: ...\nclass Box:\n    def put[U](self, u: U) -> U: ...\n"
  has(idx(src, "python"), { "generic[T](x: T) -> T [1]", "put[U](self, u: U) -> U [3]" })
end)

case("python_method_shows_every_decorator", function()
  local src = "class Server:\n    @staticmethod\n    @cache\n    @retry(3)\n    def port() -> int:\n        return 1\n"
  has(idx(src, "python"), { "@staticmethod @cache @retry(3) port() -> int [2-6]" })
end)

case("python_definitions_inside_a_function_are_not_listed", function()
  local src = "def outer():\n    LIMIT = 1\n    def inner():\n        pass\n    class Local:\n        pass\n"
  local out = idx(src, "python")
  has(out, { "outer()" })
  helpers.lacks(out, { "LIMIT", "inner", "Local" })
end)
