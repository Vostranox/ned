; A sample query.
((identifier) @constant
  (#match? @constant "^[A-Z][A-Z_]+$"))
(function_item name: (identifier) @function)
["if" "else"] @keyword
