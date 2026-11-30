; Curated C / C++ highlights for koda-edit
(type_identifier) @type
(primitive_type) @type.builtin
(field_identifier) @property
(namespace_identifier) @namespace
(function_declarator declarator: (identifier) @function)
(call_expression function: (identifier) @function.call)

[
  "alignas" "alignof" "auto" "break" "case" "catch" "class" "const"
  "constexpr" "consteval" "constinit" "continue" "co_await" "co_return"
  "co_yield" "decltype" "default" "delete" "do" "else" "enum"
  "explicit" "export" "extern" "for" "friend" "goto" "if" "inline"
  "mutable" "namespace" "new" "noexcept" "operator" "private"
  "protected" "public" "register" "return" "sizeof" "static"
  "static_assert" "struct" "switch" "template" "this" "thread_local"
  "throw" "try" "typedef" "typename" "union" "using" "virtual"
  "volatile" "while" "concept" "requires"
] @keyword

(true) @constant.builtin
(false) @constant.builtin
(null) @constant.builtin
(string_literal) @string
(raw_string_literal) @string
(char_literal) @string
(number_literal) @number
(comment) @comment
