local th = require("maki.test_helpers")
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

case("php_declarations_show_their_keyword_and_modifiers", function()
  local src = [==[<?php
use App\Models\Post as BlogPost, App\Other\Thing;
use function App\Helpers\{format_name, parse as parseIt};

const A = 1, B = 2;

final readonly class UserService
{
    public static ?int $count = 0;
    final public static function create(array $data): self {}
}

interface Repository extends Base, Other {}

trait Loggable {}

enum Status: string implements HasLabel
{
    case Active = 'a';
    case Inactive = 'i';
}
]==]
  local out = idx(src, "php")
  has(out, {
    "App\\{Helpers\\{format_name, parse}, Models\\Post, Other\\Thing}",
    "A [5]",
    "B [5]",
    "final readonly class UserService [7-11]",
    "public static ?int $count",
    "final public static function create(array $data): self [10]",
    "interface Repository extends Base, Other [13]",
    "trait Loggable [15]",
    "enum Status: string implements HasLabel [17-21]",
    "Active, Inactive",
  })
  helpers.lacks(out, { "BlogPost", "parseIt" })
end)

case("php_declarations_inside_a_body_are_not_listed", function()
  local src = [==[<?php
class Service
{
    public function process(): void {
        function localHelper() {}
        $handler = new class { public function hidden() {} };
    }
}

function topLevel(): void {
    function nested() {}
}
]==]
  local out = idx(src, "php")
  has(out, { "public function process(): void [4-7]", "function topLevel(): void [10-12]" })
  helpers.lacks(out, { "localHelper", "hidden", "nested" })
end)
