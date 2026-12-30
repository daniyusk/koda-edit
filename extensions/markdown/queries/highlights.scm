; Markdown blocks. Emphasis, links and code spans are in highlights-inline.scm.
(atx_heading) @markup.heading
(setext_heading) @markup.heading

[
  (indented_code_block)
  (fenced_code_block)
] @markup.raw

(fenced_code_block_delimiter) @punctuation.delimiter
(info_string) @label
(code_fence_content) @none

(block_quote) @markup.quote

[
  (block_continuation)
  (block_quote_marker)
  (thematic_break)
] @punctuation.delimiter

[
  (list_marker_plus)
  (list_marker_minus)
  (list_marker_star)
  (list_marker_dot)
  (list_marker_parenthesis)
  (task_list_marker_checked)
  (task_list_marker_unchecked)
] @operator

(pipe_table_header) @markup.strong
(pipe_table_delimiter_row) @punctuation.delimiter

(link_label) @markup.link.label
(link_destination) @markup.link
(link_title) @string
(html_block) @comment
[
  (minus_metadata)
  (plus_metadata)
] @comment
(backslash_escape) @string.escape
