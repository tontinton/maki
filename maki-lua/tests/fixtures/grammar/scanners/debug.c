#include "tree_sitter/parser.h"

extern void tree_sitter_debug_message(const char *, size_t);

enum { BANG };

void *tree_sitter_fixture_external_scanner_create(void) { return NULL; }
void tree_sitter_fixture_external_scanner_destroy(void *payload) {}
unsigned tree_sitter_fixture_external_scanner_serialize(void *payload, char *buffer) { return 0; }
void tree_sitter_fixture_external_scanner_deserialize(void *payload, const char *buffer, unsigned length) {}

bool tree_sitter_fixture_external_scanner_scan(void *payload, TSLexer *lexer, const bool *valid_symbols) {
  while (lexer->lookahead == ' ' || lexer->lookahead == '\t' || lexer->lookahead == '\n' || lexer->lookahead == '\r') {
    lexer->advance(lexer, true);
  }
  if (!valid_symbols[BANG] || lexer->lookahead != '!') return false;
  tree_sitter_debug_message("bang", 1);
  lexer->advance(lexer, false);
  lexer->result_symbol = BANG;
  return true;
}
