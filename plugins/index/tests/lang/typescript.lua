local th = require("maki.test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local idx_with_meta = helpers.idx_with_meta
local has = helpers.has

case("ts_all_sections", function()
  local src = [==[/** Function docs */
import { Request, Response } from 'express';

export interface Config {
    port: number;
    host: string;
}

export type ID = string | number;

export enum Direction { Up, Down }

export const PORT: number = 3000;

export class Service {
    process(input: string): string { return input; }
}

/** Handler doc */
export function handler(req: Request): Response { return new Response(); }
]==]
  local out = idx(src, "typescript")
  has(out, {
    "imports:",
    "{ Request, Response } from 'express'",
    "types:",
    "export interface Config",
    "port: number",
    "type ID",
    "export enum Direction",
    "consts:",
    "PORT",
    "classes:",
    "export Service",
    "fns:",
    "export handler(req: Request)",
  })
end)

case("ts_class_members_have_ranged_meta", function()
  local src = [==[export class Router {
    private routes: Map<string, Function>;
    add(path: string, handler: Function): void { this.routes.set(path, handler); }
    match(url: string): Function | null { return this.routes.get(url) || null; }
}
]==]
  local text, meta = idx_with_meta(src, "typescript")
  helpers.assert_ranged_meta(text, meta, { "add(", "match(" })
end)

case("ts_multiline_value_folds_onto_one_line", function()
  local src = "export const config = merge(\n  base,\n  extra,\n);\n"
  has(idx(src, "typescript"), { "export config = merge( base, extra, ) [1-4]" })
end)

case("ts_type_parameters_touch_the_name_and_the_parameters", function()
  local src =
    "function plain<T extends object>(a: T): T { return a; }\nclass Box {\n  put<U>(u: U): U { return u; }\n}\n"
  has(idx(src, "typescript"), { "plain<T extends object>(a: T): T [1]", "put<U>(u: U): U [3]" })
end)

case("ts_declarations_inside_a_function_are_not_listed", function()
  local src = "function outer() {\n  const LIMIT = 1;\n  function inner() {}\n  class Local {}\n}\n"
  local out = idx(src, "typescript")
  has(out, { "outer()" })
  helpers.lacks(out, { "LIMIT", "inner", "Local" })
end)
