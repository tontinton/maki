local th = require("maki.test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local has = helpers.has

case("scala_all_sections", function()
  local src = [==[
package com.example

import scala.collection.mutable.Map
import java.io.File

val MaxRetries = 3

class Service(name: String) extends Base with Logging {
  def process(input: String): Boolean = true
  def shutdown(): Unit = {}
}

object Config {
  def load(path: String): Config = ???
}

trait Handler {
  def handle(req: Request): Response
}

def helper(x: Int): String = x.toString

type Callback = String => Unit
]==]
  local out = idx(src, "scala")
  has(out, {
    "imports:",
    "scala.collection.mutable.Map",
    "java.io.File",
    "mod:",
    "com.example",
    "classes:",
    "Service",
    "process",
    "shutdown",
    "Config",
    "load",
    "traits:",
    "Handler",
    "fns:",
    "helper",
    "consts:",
    "val MaxRetries",
    "types:",
    "type Callback",
  })
end)

case("scala_declarations_inside_a_body_are_not_listed", function()
  local src = [==[
class Service {
  def process[A](input: A)(implicit ord: Ordering[A]): Boolean = {
    def localHelper(x: Int): Int = x
    val localValue = 1
    class LocalClass
    true
  }
}

def topLevel(x: Int): Int = {
  object LocalObject { def hidden(): Unit = () }
  x
}
]==]
  local out = idx(src, "scala")
  has(
    out,
    { "def process[A](input: A)(implicit ord: Ordering[A]): Boolean [2-7]", "def topLevel(x: Int): Int [10-13]" }
  )
  helpers.lacks(out, { "localHelper", "localValue", "LocalClass", "LocalObject", "hidden" })
end)

case("scala_3_enums_and_package_objects", function()
  local src = [==[
package object util extends Mixin {
  def twice(x: Int): Int = x * 2
}

sealed abstract case class Point(x: Int) extends Shape

enum Color(val rgb: Int) extends Enum[Color]:
  case Red extends Color(0xFF0000)
  case Green, Blue
]==]
  has(idx(src, "scala"), {
    "package object util extends Mixin [1-3]",
    "def twice(x: Int): Int [2]",
    "sealed abstract case class Point extends Shape [5]",
    "enum Color extends Enum[Color]",
    "Red, Green, Blue",
  })
end)
