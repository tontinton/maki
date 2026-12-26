local th = require("@maki/test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local idx_with_meta = helpers.idx_with_meta
local has = helpers.has
local lacks = helpers.lacks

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
  })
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

case("swift_signatures_follow_the_source", function()
  local src = [==[
import struct Foo.Bar

/// A vehicle.
@MainActor
public final class Vehicle<T: Hashable>: Base, Drawable where T: Codable {
    public private(set) var name: String = ""
    static let shared = Vehicle()
    public init?(name: String, _ other: Int = 3) throws {}
    @discardableResult
    public static func start<U>(at speed: Double, _ done: @escaping () -> Void) async throws -> Bool { true }
}

public indirect enum Shape: String {
    case square = "s", circle
    func area() -> Double { 0 }
}

protocol Drawable: AnyObject {
    var size: Int { get set }
    func draw(in context: Context) -> Bool
}

public typealias Handler<T> = (T) -> Void
let limit: Int = 100
var counter = 0
func process(_ input: String) rethrows -> Bool { true }
func == (lhs: Shape, rhs: Shape) -> Bool { true }
]==]
  local out = idx(src, "swift")
  has(out, {
    "  Foo.Bar",
    "public final class Vehicle<T: Hashable>: Base, Drawable [3-11]",
    "public private(set) var name: String [6]",
    "static let shared [7]",
    "public init?(name: String, _ other: Int = 3) throws [8]",
    "public static func start<U>(at speed: Double, _ done: @escaping () -> Void) async throws -> Bool [9-10]",
    "public indirect enum Shape: String [13-16]",
    'case square = "s", circle [14], func area() -> Double [15]',
    "var size: Int [19]",
    "func draw(in context: Context) -> Bool [20]",
    "public typealias Handler<T> = (T) -> Void [23]",
    "let limit: Int [24]",
    "func process(_ input: String) rethrows -> Bool [26]",
    "func == (lhs: Shape, rhs: Shape) -> Bool [27]",
  })
  lacks(out, { "counter" })
end)
