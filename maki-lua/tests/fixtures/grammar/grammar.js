// `bang` comes from the external scanner, so each scanner variant decides
// what happens when the parser meets a `!`: match it, trap, spin forever, or
// call the debug hook.
module.exports = grammar({
  name: 'fixture',
  externals: $ => [$.bang],
  extras: _ => [/\s/],
  rules: {
    source_file: $ => repeat(choice($.word, $.bang)),
    word: _ => /[a-z]+/,
  },
});
