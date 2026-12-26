local th = require("@maki/test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local has = helpers.has

case("php_all_sections", function()
  local src = [==[<?php
namespace App\Services;

use App\Models\User;

const VERSION = "1.0";

class UserService extends BaseService implements Serializable
{
    private string $name;
    public function __construct(string $name) {}
    public function find(int $id): ?User {}
    public static function create(array $data): self {}
}

interface Repository
{
    public function getById(int $id): mixed;
    public function save(object $entity): void;
}

trait Loggable
{
}

function helper(string $input): string {}

enum Status
{
    case Active;
    case Inactive;
}
]==]
  local out = idx(src, "php")
  has(out, {
    "mod:",
    "App\\Services",
    "imports:",
    "App\\Models\\User",
    "consts:",
    "VERSION",
    "classes:",
    "UserService extends BaseService implements Serializable",
    "public function __construct(string $name)",
    "public function find(int $id): ?User",
    "public static function create(array $data): self",
    "traits:",
    "Repository",
    "Loggable",
    "fns:",
    "helper(string $input): string",
    "types:",
    "enum Status",
  })
end)

case("php_use_forms_and_declaration_lists", function()
  local src = [==[<?php
use App\Models\Post as P, App\Other;
use function /**/ App\helpers\fmt;
use App\Group\{First, Second as S};

const LOW = 1, HIGH = OTHER;

interface Store extends Readable, Writable
{
}

final class Point extends /* base */ Shape implements Countable, Stringable
{
    public int $x = 0, $y = 0;
}

enum Suit: string implements HasLabel
{
    case Hearts = 'h';
    case Spades = 's';
}
]==]
  local out = idx(src, "php")
  has(out, {
    "  App\\{Group\\{First, Second}, Models\\Post, Other, helpers\\fmt}",
    "  LOW [6]",
    "  HIGH [6]",
    "  Store extends Readable, Writable [8-10]",
    "  final Point extends Shape implements Countable, Stringable [12-15]",
    "    public int $x $y [14]",
    "  enum Suit: string implements HasLabel [17-21]",
    "    Hearts, Spades",
  })
end)
