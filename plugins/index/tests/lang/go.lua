local th = require("@maki/test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local idx_with_meta = helpers.idx_with_meta
local has = helpers.has

case("go_all_sections", function()
  local src = [==[
package main

import (
	"fmt"
	"os"
)

const MaxRetries = 3

const (
	A = 1
	B = 2
)

var GlobalVar = "hello"

type Point struct {
	X int
	Y int
}

type Reader interface {
	Read(p []byte) (int, error)
}

type Alias = int

// Method doc
func (p *Point) Distance() float64 {
	return 0
}

func main() {
	fmt.Println("hello")
}
]==]
  local out = idx(src, "go")
  has(out, {
    "imports:",
    "fmt",
    "os",
    "consts:",
    "MaxRetries",
    "A",
    "B",
    "var GlobalVar",
    "types:",
    "Point struct",
    "X int",
    "Y int",
    "Reader interface",
    "Read(p []byte) (int, error)",
    "Alias = int",
    "impls:",
    "(p *Point) Distance() float64",
    "fns:",
    "main()",
  })
end)

case("go_interface_methods_have_ranged_meta", function()
  local src = [==[
package main

type Storage interface {
	Get(key string) (string, error)
	Set(key string, value string) error
	Delete(key string) error
}
]==]
  local text, meta = idx_with_meta(src, "go")
  helpers.assert_ranged_meta(text, meta, { "Get(key", "Set(key", "Delete(key" })
end)

case("go_declarations_inside_a_function_are_not_listed", function()
  local src = [==[
package main

func outer() {
	type local struct{ hidden int }
	const inner = 1
	var table = []struct{ name string }{}
	_ = table
}
]==]
  local out = idx(src, "go")
  has(out, { "outer()" })
  helpers.lacks(out, { "local", "hidden", "inner", "name string" })
end)

case("go_generics_and_long_types_stay_whole", function()
  local long = "func(c *Controller, prev, received, next []Message, records []RecordNumberInfo)"
  local src = "package main\n\nfunc keys[K comparable, V any](m map[K]V) []K { return nil }\n\ntype Write = "
    .. long
    .. "\n\ntype Stringer interface {\n\tio.Writer\n}\n"
  has(idx(src, "go"), { "keys[K comparable, V any](m map[K]V) []K", "Write = " .. long, "io.Writer [8]" })
end)

case("go_multiline_types_fold_onto_one_line", function()
  local src = [==[
package main

type Handler func(a int,
	b string) (int,
	error)

type Server struct {
	io.Reader
	hooks struct {
		before func()
	}
}
]==]
  local out = idx(src, "go")
  has(out, { "Handler func(a int, b string) (int, error)", "io.Reader", "hooks struct { before func() }" })
end)

case("go_names_declared_together", function()
  local src = [==[
package main

type Copy struct {
	Src, Dst string
}

var first, second int
]==]
  has(idx(src, "go"), { "Src, Dst string", "var first, second int" })
end)
