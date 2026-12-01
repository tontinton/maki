local th = require("maki.test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local idx_with_meta = helpers.idx_with_meta
local has = helpers.has

case("swift_all_sections", function()
  local src = [==[
import Foundation
import UIKit

public class Vehicle {
    public var name: String
    public init(name: String) {}
    public func start() {}
}

public struct Point {
    var x: Double
    var y: Double
}

public enum Direction {
    case north
    case south
}

public protocol Drawable {
    func draw()
}

extension Vehicle: Drawable {
    func draw() {}
}

public func process(input: String) -> Bool { return true }

let MAX_COUNT = 100
]==]
  local out = idx(src, "swift")
  has(out, {
    "imports:",
    "Foundation",
    "UIKit",
    "classes:",
    "Vehicle",
    "public var name",
    "public init",
    "public func start",
    "types:",
    "Point",
    "Direction",
    "traits:",
    "protocol Drawable",
    "func draw()",
    "impls:",
    "extension Vehicle",
    "fns:",
    "process",
    "consts:",
    "let MAX_COUNT",
  })
end)

case("swift_signatures_show_modifiers_parameters_and_return_types", function()
  local src = [==[
struct Store<Key: Hashable>: Sendable {
    @available(*, deprecated)
    public static func load<T>(_ key: Key, fallback: T? = nil) async throws -> T? { fallback }
    public mutating func reset() {}
    init?(path: String) {}
    static let shared: Int = 1
}

enum Direction: String {
    case north, south
    case east
    func turned() -> Direction { self }
}

protocol Named {
    var name: String { get }
}

typealias Callback = (Int) -> Void
]==]
  has(idx(src, "swift"), {
    "struct Store<Key: Hashable>: Sendable [1-7]",
    "public static func load<T>(_ key: Key, fallback: T? = nil) async throws -> T? [2-3]",
    "public mutating func reset() [4]",
    "init?(path: String) [5]",
    "static let shared: Int",
    "north, south, east, func turned() -> Direction [12]",
    "var name: String",
    "typealias Callback = (Int) -> Void [19]",
  })
end)

case("swift_declarations_inside_a_body_are_not_listed", function()
  local src = [==[
class Engine {
    func start() {
        func localHelper() {}
        let localValue = 1
        struct LocalStruct {}
    }
}

func topLevel() {
    class LocalClass { func hidden() {} }
}
]==]
  local out = idx(src, "swift")
  has(out, { "func start() [2-6]", "func topLevel() [9-11]" })
  helpers.lacks(out, { "localHelper", "localValue", "LocalStruct", "LocalClass", "hidden" })
end)

case("swift_class_methods_have_ranged_meta", function()
  local src = [==[
public class Engine {
    public func start() {
        print("started")
    }
    public func stop() {
        print("stopped")
    }
}
]==]
  local text, meta = idx_with_meta(src, "swift")
  helpers.assert_ranged_meta(text, meta, { "func start", "func stop" })
end)
