local th = require("@maki/test_helpers")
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

case("scala_signatures_follow_the_source", function()
  local src = [==[
import cats.{Eq, syntax.eq.*}

final case class Point[A](x: A, y: A)(implicit ev: Eq[A]) extends Shape

trait Monoid[A] {
  def zero: A
  def combine(x: A, y: A): A
  val name: String
  protected lazy val cache = Map.empty[A, A]
}

object Monoid {
  inline def apply[A](using m: Monoid[A])(x: A): Monoid[A] = m
}

enum Color(val rgb: Int) extends Paint:
  case Red extends Color(0xff0000)
  case Green, Blue

opaque type Id = Long
]==]
  local out = idx(src, "scala")
  has(out, {
    "cats.{Eq, syntax.eq.*}",
    "final case class Point[A](x: A, y: A)(implicit ev: Eq[A]) extends Shape [3]",
    "trait Monoid[A] [5-10]",
    "def zero: A [6]",
    "def combine(x: A, y: A): A [7]",
    "val name: String [8]",
    "protected lazy val cache [9]",
    "inline def apply[A](using m: Monoid[A])(x: A): Monoid[A] [13]",
    "enum Color(val rgb: Int) extends Paint",
    "Red, Green, Blue",
    "opaque type Id = Long [20]",
  })
end)
