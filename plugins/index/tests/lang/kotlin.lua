local th = require("maki.test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local idx_with_meta = helpers.idx_with_meta
local has = helpers.has

local FIELD_COUNT = 12

case("kotlin_all_sections", function()
  local src = [==[
package com.example

import kotlin.collections.List
import java.io.File

const val MAX_SIZE = 100
val SOME_CONST = "value"

typealias StringList = List<String>

data class User(val name: String, val age: Int) : Comparable<User> {
    fun greet(): String = "Hello $name"
}

object Singleton {
    fun instance(): Singleton = this
}

fun topLevel(x: Int): Int = x

enum class Color {
    RED, GREEN, BLUE
}
]==]
  local out = idx(src, "kotlin")
  has(out, {
    "mod:",
    "com.example",
    "imports:",
    "kotlin.collections.List",
    "consts:",
    "MAX_SIZE",
    "types:",
    "StringList",
    "classes:",
    "User",
    "greet",
    "Singleton",
    "instance",
    "Color",
    "fns:",
    "topLevel",
  })
end)

case("kotlin_class_members_have_ranged_meta", function()
  local src = [==[
class Account(val id: Int) {
    val balance: Double = 0.0
    fun deposit(amount: Double) {
        println(amount)
    }
    fun withdraw(amount: Double): Boolean {
        return true
    }
}
]==]
  local text, meta = idx_with_meta(src, "kotlin")
  helpers.assert_ranged_meta(text, meta, { "deposit", "withdraw" })
end)

case("kotlin_companion_object_members", function()
  local src = [==[
class SessionViewModel : ViewModel() {
    fun start() {}
    companion object {
        private const val TAG = "Session"
        fun create(): SessionViewModel = SessionViewModel()
    }
}
]==]
  local text, meta = idx_with_meta(src, "kotlin")
  has(text, { "SessionViewModel", "start", "companion private const val TAG", "companion fun create()" })
  helpers.assert_ranged_meta(text, meta, { "companion fun create()" })
end)

case("kotlin_const_val_is_a_const_whatever_its_case", function()
  local src = [==[
private const val lowerConst = "x"
val plainLower = 4
]==]
  local out = idx(src, "kotlin")
  has(out, { "consts:", "private const val lowerConst" })
  helpers.lacks(out, { "plainLower" })
end)

case("kotlin_enum_class_lists_properties_and_companion_members", function()
  local src = [==[
enum class E {
  V0, V1;
  val p = 1
  fun m() {}
  companion object {
    val DEFAULT = 1
    fun of() {}
  }
}
]==]
  local out = idx(src, "kotlin")
  has(out, { "V0", "V1", "val p", "fun m()", "companion val DEFAULT", "companion fun of()" })
end)

case("kotlin_companion_properties_stay_out_of_the_field_limit", function()
  local fields = {}
  for i = 1, FIELD_COUNT do
    fields[i] = "  val f" .. i .. " = 0"
  end
  local src = "class C {\n  companion object {\n    val c1 = 1\n  }\n" .. table.concat(fields, "\n") .. "\n}\n"
  local out = idx(src, "kotlin")
  has(out, { "companion val c1", "val f8", "[4 more truncated]" })
  helpers.lacks(out, { "val f9" })
end)
