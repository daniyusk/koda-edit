; Curated TypeScript / JavaScript highlights for koda-edit
(type_identifier) @type
(predefined_type) @type.builtin
(property_identifier) @property
(function_declaration name: (identifier) @function)
(method_definition name: (property_identifier) @function.method)
(call_expression function: (identifier) @function.call)

[
  "as" "async" "await" "break" "case" "catch" "class" "const"
  "continue" "debugger" "default" "delete" "do" "else" "enum"
  "export" "extends" "finally" "for" "from" "function" "if"
  "implements" "import" "in" "instanceof" "interface" "let"
  "new" "of" "private" "protected" "public" "readonly" "return"
  "static" "switch" "throw" "try" "type" "typeof" "var" "void"
  "while" "with" "yield"
] @keyword

(true) @constant.builtin
(false) @constant.builtin
(null) @constant.builtin
(undefined) @constant.builtin
(string) @string
(template_string) @string
(number) @number
(comment) @comment
