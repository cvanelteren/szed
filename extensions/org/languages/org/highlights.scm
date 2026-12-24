; Headings and outline stars
(headline
  (stars) @punctuation.special
  (item) @title)

(headline
  (item
    (expr) @keyword
    (#match? @keyword "^(TODO|NEXT|STARTED|IN-PROGRESS|WAITING|HOLD)$")))

(headline
  (item
    (expr) @comment
    (#match? @comment "^(DONE|CANCELLED|CANCELED)$")))

(headline
  (item
    (expr) @attribute
    (#match? @attribute "^\\[#.[A-Za-z0-9]?\\]$")))

(tag_list
  (tag) @tag)

; File directives (#+TITLE:, #+TODO:, etc.)
(directive
  name: (expr) @keyword
  value: (value)? @string)

; Comments
(comment) @comment

; Property and logbook drawers
(property_drawer
  (property
    name: (expr) @property
    value: (value)? @string))

(drawer
  name: (expr) @keyword)

; Source and generic blocks
(block
  name: (expr) @keyword
  parameter: (expr)* @attribute
  contents: (contents)? @text.literal)

; Planning timestamps (SCHEDULED / DEADLINE / CLOSED)
(plan
  (entry
    name: (entry_name) @keyword
    timestamp: (timestamp) @constant))

(timestamp) @constant

; Checkboxes and list bullets
(listitem
  (bullet) @punctuation.list_marker)

(checkbox) @boolean

; Tables
(table
  (row
    (cell) @string.special))

(hr) @punctuation.delimiter

; Links and footnotes
(expr) @text

(fndef
  label: (expr) @label)
