; Curated Python highlights for koda-edit
(identifier) @variable
(attribute attribute: (identifier) @property)
(function_definition name: (identifier) @function)
(class_definition name: (identifier) @type)
(call function: (identifier) @function.call)
(decorator) @attribute

[
  "and" "as" "assert" "async" "await" "break" "class" "continue" "def"
  "del" "elif" "else" "except" "finally" "for" "from" "global" "if"
  "import" "in" "is" "lambda" "match" "nonlocal" "not" "or" "pass"
  "raise" "return" "try" "while" "with" "yield"
] @keyword

(true) @constant.builtin
(false) @constant.builtin
(none) @constant.builtin
(string) @string
(integer) @number
(float) @number
(comment) @comment
