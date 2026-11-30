local th = require("@maki/test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local idx_with_meta = helpers.idx_with_meta
local has = helpers.has
local lacks = helpers.lacks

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
  has(text, { "SessionViewModel", "start", "companion.private const val TAG", "companion.fun create()" })
  helpers.assert_ranged_meta(text, meta, { "companion.fun create()" })
end)

case("kotlin_signatures_keep_types_and_receivers", function()
  local src = [==[
/** Doubles it. */
fun <T : Number> List<T>.doubled(factor: Int = 2): List<T> = this

val String.lastChar: Char
    get() = this[length - 1]

const val LIMIT: Int = 3

class Box<T> private constructor(val value: T) : Comparable<Box<T>> {
    @Volatile private var hits: Long = 0
}

fun interface Callback {
    fun call()
}
]==]
  local out = idx(src, "kotlin")
  has(out, {
    "fun <T : Number> List<T>.doubled(factor: Int = 2): List<T> [1-2]",
    "const val LIMIT: Int [7]",
    "class Box<T> private constructor(val value: T) : Comparable<Box<T>> [9-11]",
    "private var hits: Long [10]",
    "fun interface Callback [13-15]",
  })
  lacks(out, { "lastChar" })
end)

case("kotlin_enum_entries_listed", function()
  local src = [==[
enum class Planet(val mass: Double) {
    MERCURY(3.3e23),
    VENUS(4.8e24) {
        override fun label() = "venus"
    };

    val heavy = mass > 4e24
    open fun label() = name
}
]==]
  local out = idx(src, "kotlin")
  has(out, { "enum class Planet(val mass: Double) [1-9]", "MERCURY, VENUS, val heavy [7], open fun label() [8]" })
  lacks(out, { "enum enum" })
end)

case("kotlin_companion_fields_truncate_on_their_own", function()
  local src = [==[
class Limits {
    val first = 1
    companion object {
        const val A = 1
        const val B = 2
        const val C = 3
        const val D = 4
        const val E = 5
        const val F = 6
        const val G = 7
        const val H = 8
        const val I = 9
    }
    val second = 2
}
]==]
  local out = idx(src, "kotlin")
  has(out, { "val first [2]", "companion.const val H [11]", "companion.[1 more truncated]", "val second [14]" })
  lacks(out, { "const val I" })
end)

case("kotlin_enum_companion_fields_still_truncate", function()
  local src = [==[
enum class Level {
    LOW, HIGH;

    companion object {
        const val A = 1
        const val B = 2
        const val C = 3
        const val D = 4
        const val E = 5
        const val F = 6
        const val G = 7
        const val H = 8
        const val I = 9
    }
}
]==]
  local out = idx(src, "kotlin")
  has(out, { "LOW, HIGH, companion.const val A [5]", "companion.[1 more truncated]" })
  lacks(out, { "const val I" })
end)
