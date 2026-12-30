; Text inside Markdown paragraphs, headings and table cells.
(emphasis) @markup.italic
(strong_emphasis) @markup.strong
(strikethrough) @comment

(code_span) @markup.raw

[
  (emphasis_delimiter)
  (code_span_delimiter)
] @punctuation.delimiter

[
  (link_text)
  (link_label)
  (image_description)
] @markup.link.label

[
  (link_destination)
  (uri_autolink)
  (email_autolink)
] @markup.link

(link_title) @string
(html_tag) @tag

[
  (backslash_escape)
  (hard_line_break)
  (entity_reference)
  (numeric_character_reference)
] @string.escape
