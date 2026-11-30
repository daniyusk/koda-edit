; Curated Rust highlights for koda-edit
(type_identifier) @type
(primitive_type) @type.builtin
(field_identifier) @property

((identifier) @constructor
 (#match? @constructor "^[A-Z]"))

((identifier) @constant
 (#match? @constant "^[A-Z][A-Z0-9_]+$"))

(self) @variable.builtin
(mutable_specifier) @keyword
(crate) @keyword
(super) @keyword

[
  "as" "async" "await" "break" "const" "continue" "dyn" "else" "enum"
  "extern" "fn" "for" "if" "impl" "in" "let" "loop" "match" "mod"
  "move" "pub" "ref" "return" "static" "struct" "trait" "type"
  "unsafe" "use" "where" "while"
] @keyword

(function_item name: (identifier) @function)
(call_expression function: (identifier) @function.call)
(macro_invocation macro: (identifier) @function.macro)

(line_comment) @comment
((line_comment) @comment.documentation
 (#match? @comment.documentation "^///"))
(block_comment) @comment

(string_literal) @string
(raw_string_literal) @string
(char_literal) @string
(integer_literal) @number
(float_literal) @number
(boolean_literal) @constant.builtin
