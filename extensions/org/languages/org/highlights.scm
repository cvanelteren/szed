; Headings and outline stars
(stars) @title

(headline
  (item) @title)

; Headline TODO / workflow keywords (first token of headline item)
(headline
  (item
    . (expr) @keyword
    (#match? @keyword "^(TODO|NEXT|STARTED|IN-PROGRESS|WAITING|HOLD|FIXME)$")))

(headline
  (item
    . (expr) @comment
    (#match? @comment "^(DONE|CANCELLED|CANCELED)$")))

; Priority cookies ([#A], [#B], [#C]) at start of headline or right after TODO keyword
(headline
  (item
    . (expr) @attribute
    (#match? @attribute "^\\[#[A-Za-z0-9]\\]$")))

(headline
  (item
    . (expr)
    . (expr) @attribute
    (#match? @attribute "^\\[#[A-Za-z0-9]\\]$")))

; Progress / statistics cookies ([1/3], [50%])
(item
  (expr) @number
  (#match? @number "^\\[([0-9]*/[0-9]*|[0-9]+%)\\]$"))

(paragraph
  (expr) @number
  (#match? @number "^\\[([0-9]*/[0-9]*|[0-9]+%)\\]$"))

; Headline tags (:work:urgent:)
(tag_list) @tag

; File directives (#+TITLE:, #+AUTHOR:, #+STARTUP:, etc.)
(directive
  "#+" @keyword
  name: (expr) @keyword
  ":" @keyword
  value: (value)? @string)

((directive
  "#+"
  name: (expr) @_directive_name
  value: (value) @title)
  (#match? @_directive_name "^[Tt][Ii][Tt][Ll][Ee]$"))

; Comments
(comment) @comment

; Property and generic drawers (:PROPERTIES:, :LOGBOOK:, etc.)
(property_drawer
  ":properties:" @keyword
  ":end:" @keyword)

(property
  ":" @punctuation.markup
  name: (expr) @attribute
  ":" @punctuation.markup
  value: (value)? @string)

(drawer
  ":" @keyword
  name: (expr) @keyword
  ":" @keyword
  ":end:" @keyword)

; Source, quote, example, and dynamic blocks
(block
  "#+begin_" @keyword
  name: (expr) @keyword
  parameter: (expr)* @attribute
  contents: (contents)? @text.literal
  "#+end_" @keyword
  end_name: (expr) @keyword)

((block
  "#+begin_"
  name: (expr) @_block_name
  contents: (contents) @emphasis)
  (#match? @_block_name "^[Qq][Uu][Oo][Tt][Ee]$"))

(dynamic_block
  "#+begin:" @keyword
  name: (expr) @keyword
  parameter: (expr)* @attribute
  "#+end:" @keyword
  end_name: (expr)? @keyword)

; Planning lines (SCHEDULED / DEADLINE / CLOSED) and timestamps
(plan
  (entry
    name: (entry_name) @keyword
    ":" @keyword))

(timestamp) @constant

; List bullets and checkboxes
(listitem
  (bullet) @punctuation.markup)

(checkbox) @boolean

(checkbox
  status: (expr) @constant
  (#eq? @constant "-"))

(checkbox
  status: (expr) @string
  (#any-of? @string "x" "X"))

; Tables, table formulas, and horizontal rules
(cell
  "|" @punctuation.markup)

(row
  "|" @punctuation.markup)

(hr) @punctuation.markup

(formula
  "#+tblfm:" @keyword
  formula: (expr)* @text.literal)

(paragraph
  . (expr) @punctuation.markup .
  (#match? @punctuation.markup "^-{5,}$"))

; Footnote definitions and inline footnote references
(fndef
  "[fn:" @label
  label: (expr) @label
  "]" @label)

(paragraph
  (expr) @label
  (#match? @label "^\\[fn:[^\\]]+\\][.,;:!?)]?$"))

(description
  (expr) @label
  (#match? @label "^\\[fn:[^\\]]+\\][.,;:!?)]?$"))

(item
  (expr) @label
  (#match? @label "^\\[fn:[^\\]]+\\][.,;:!?)]?$"))

; LaTeX environments
(latex_env
  "\\begin{" @keyword
  name: (name) @type
  "}" @keyword
  contents: (contents)? @embedded
  "\\end{" @keyword
  (name) @type
  "}" @keyword)

; Inline emphasis: *bold* (1 to 4 words)
(paragraph
  (expr) @emphasis.strong
  (#match? @emphasis.strong "^[(]*\\*[^*\\s]+\\*[.,;:!?)]?$"))

(paragraph
  (expr) @emphasis.strong.open
  .
  (expr) @emphasis.strong.close
  (#match? @emphasis.strong.open "^[(]*\\*[^*\\s]+$")
  (#match? @emphasis.strong.close "^[^*\\s]+\\*[.,;:!?)]?$"))

(paragraph
  (expr) @emphasis.strong.open
  .
  (expr) @emphasis.strong.mid
  .
  (expr) @emphasis.strong.close
  (#match? @emphasis.strong.open "^[(]*\\*[^*\\s]+$")
  (#match? @emphasis.strong.mid "^[^*\\s]+$")
  (#match? @emphasis.strong.close "^[^*\\s]+\\*[.,;:!?)]?$"))

(paragraph
  (expr) @emphasis.strong.open
  .
  (expr) @emphasis.strong.mid1
  .
  (expr) @emphasis.strong.mid2
  .
  (expr) @emphasis.strong.close
  (#match? @emphasis.strong.open "^[(]*\\*[^*\\s]+$")
  (#match? @emphasis.strong.mid1 "^[^*\\s]+$")
  (#match? @emphasis.strong.mid2 "^[^*\\s]+$")
  (#match? @emphasis.strong.close "^[^*\\s]+\\*[.,;:!?)]?$"))

; Inline emphasis: /italic/ (1 to 4 words)
(paragraph
  (expr) @emphasis
  (#match? @emphasis "^[(]*/[^/\\s]+/[.,;:!?)]?$"))

(paragraph
  (expr) @emphasis.open
  .
  (expr) @emphasis.close
  (#match? @emphasis.open "^[(]*/[^/\\s]+$")
  (#match? @emphasis.close "^[^/\\s]+/[.,;:!?)]?$"))

(paragraph
  (expr) @emphasis.open
  .
  (expr) @emphasis.mid
  .
  (expr) @emphasis.close
  (#match? @emphasis.open "^[(]*/[^/\\s]+$")
  (#match? @emphasis.mid "^[^/\\s]+$")
  (#match? @emphasis.close "^[^/\\s]+/[.,;:!?)]?$"))

(paragraph
  (expr) @emphasis.open
  .
  (expr) @emphasis.mid1
  .
  (expr) @emphasis.mid2
  .
  (expr) @emphasis.close
  (#match? @emphasis.open "^[(]*/[^/\\s]+$")
  (#match? @emphasis.mid1 "^[^/\\s]+$")
  (#match? @emphasis.mid2 "^[^/\\s]+$")
  (#match? @emphasis.close "^[^/\\s]+/[.,;:!?)]?$"))

; Inline code ~code~ and verbatim =verbatim= (1 to 3 words)
(paragraph
  (expr) @text.literal
  (#match? @text.literal "^[(]*(~[^~\\s]+~|=[^=\\s]+=)[.,;:!?)]?$"))

(item
  (expr) @text.literal
  (#match? @text.literal "^[(]*(~[^~\\s]+~|=[^=\\s]+=)[.,;:!?)]?$"))

(paragraph
  (expr) @text.literal.open
  .
  (expr) @text.literal.close
  (#match? @text.literal.open "^[(]*~[^~\\s]+$")
  (#match? @text.literal.close "^[^~\\s]+~[.,;:!?)]?$"))

(paragraph
  (expr) @text.literal.open
  .
  (expr) @text.literal.mid
  .
  (expr) @text.literal.close
  (#match? @text.literal.open "^[(]*~[^~\\s]+$")
  (#match? @text.literal.mid "^[^~\\s]+$")
  (#match? @text.literal.close "^[^~\\s]+~[.,;:!?)]?$"))

(paragraph
  (expr) @text.literal.open
  .
  (expr) @text.literal.close
  (#match? @text.literal.open "^[(]*=[^=\\s]+$")
  (#match? @text.literal.close "^[^=\\s]+=[.,;:!?)]?$"))

(paragraph
  (expr) @text.literal.open
  .
  (expr) @text.literal.mid
  .
  (expr) @text.literal.close
  (#match? @text.literal.open "^[(]*=[^=\\s]+$")
  (#match? @text.literal.mid "^[^=\\s]+$")
  (#match? @text.literal.close "^[^=\\s]+=[.,;:!?)]?$"))

; Inline +strikethrough+ (1 to 3 words)
(paragraph
  (expr) @comment
  (#match? @comment "^[(]*\\+[^+\\s]+\\+[.,;:!?)]?$"))

(paragraph
  (expr) @comment.strike.open
  .
  (expr) @comment.strike.close
  (#match? @comment.strike.open "^[(]*\\+[^+\\s]+$")
  (#match? @comment.strike.close "^[^+\\s]+\\+[.,;:!?)]?$"))

(paragraph
  (expr) @comment.strike.open
  .
  (expr) @comment.strike.mid
  .
  (expr) @comment.strike.close
  (#match? @comment.strike.open "^[(]*\\+[^+\\s]+$")
  (#match? @comment.strike.mid "^[^+\\s]+$")
  (#match? @comment.strike.close "^[^+\\s]+\\+[.,;:!?)]?$"))

; Inline _underline_ (1 to 3 words)
(paragraph
  (expr) @emphasis
  (#match? @emphasis "^[(]*_[^_\\s]+_[.,;:!?)]?$"))

(paragraph
  (expr) @emphasis.under.open
  .
  (expr) @emphasis.under.close
  (#match? @emphasis.under.open "^[(]*_[^_\\s]+$")
  (#match? @emphasis.under.close "^[^_\\s]+_[.,;:!?)]?$"))

(paragraph
  (expr) @emphasis.under.open
  .
  (expr) @emphasis.under.mid
  .
  (expr) @emphasis.under.close
  (#match? @emphasis.under.open "^[(]*_[^_\\s]+$")
  (#match? @emphasis.under.mid "^[^_\\s]+$")
  (#match? @emphasis.under.close "^[^_\\s]+_[.,;:!?)]?$"))

; Inline links: bare URLs, [[url]], and [[url][description]]
(paragraph
  (expr) @link_uri
  (#match? @link_uri "^(https?|ftp|mailto|file|id)://"))

(item
  (expr) @link_uri
  (#match? @link_uri "^(https?|ftp|mailto|file|id)://"))

(paragraph
  (expr) @link_uri
  (#match? @link_uri "^\\[\\[[^\\[\\]]+\\]\\][.,;:!?)]?$"))

(item
  (expr) @link_uri
  (#match? @link_uri "^\\[\\[[^\\[\\]]+\\]\\][.,;:!?)]?$"))

(paragraph
  (expr) @link_text
  (#match? @link_text "^\\[\\[[^\\[\\]]+\\]\\[[^\\[\\]]+\\]\\][.,;:!?)]?$"))

(item
  (expr) @link_text
  (#match? @link_text "^\\[\\[[^\\[\\]]+\\]\\[[^\\[\\]]+\\]\\][.,;:!?)]?$"))

(paragraph
  (expr) @link_text.open
  .
  (expr) @link_text.close
  (#match? @link_text.open "^\\[\\[[^\\[\\]]+\\]\\[[^\\[\\]]+$")
  (#match? @link_text.close "^[^\\[\\]]+\\]\\][.,;:!?)]?$"))

(paragraph
  (expr) @link_text.open
  .
  (expr) @link_text.mid
  .
  (expr) @link_text.close
  (#match? @link_text.open "^\\[\\[[^\\[\\]]+\\]\\[[^\\[\\]]+$")
  (#match? @link_text.mid "^[^\\[\\]]+$")
  (#match? @link_text.close "^[^\\[\\]]+\\]\\][.,;:!?)]?$"))

(paragraph
  (expr) @link_text.open
  .
  (expr) @link_text.mid1
  .
  (expr) @link_text.mid2
  .
  (expr) @link_text.close
  (#match? @link_text.open "^\\[\\[[^\\[\\]]+\\]\\[[^\\[\\]]+$")
  (#match? @link_text.mid1 "^[^\\[\\]]+$")
  (#match? @link_text.mid2 "^[^\\[\\]]+$")
  (#match? @link_text.close "^[^\\[\\]]+\\]\\][.,;:!?)]?$"))

; Multi-word [[wiki link]] without description (2 to 3 words)
(paragraph
  (expr) @link_uri.open
  .
  (expr) @link_uri.close
  (#match? @link_uri.open "^\\[\\[[^\\[\\]]+$")
  (#match? @link_uri.close "^[^\\[\\]]+\\]\\][.,;:!?)]?$"))

(paragraph
  (expr) @link_uri.open
  .
  (expr) @link_uri.mid
  .
  (expr) @link_uri.close
  (#match? @link_uri.open "^\\[\\[[^\\[\\]]+$")
  (#match? @link_uri.mid "^[^\\[\\]]+$")
  (#match? @link_uri.close "^[^\\[\\]]+\\]\\][.,;:!?)]?$"))

; Inline timestamps in paragraphs and drawers (<2026-12-25 Fri> / [2026-12-25 Fri 12:00])
(paragraph
  (expr) @constant
  (#match? @constant "^[<\\[][0-9]{4}-[0-9]{2}-[0-9]{2}[>\\]][.,;:!?)]?$"))

(paragraph
  (expr) @constant.ts.open
  .
  (expr) @constant.ts.close
  (#match? @constant.ts.open "^[<\\[][0-9]{4}-[0-9]{2}-[0-9]{2}$")
  (#match? @constant.ts.close "^[^<>\\[\\]]+[>\\]][.,;:!?)]?$"))

(paragraph
  (expr) @constant.ts.open
  .
  (expr) @constant.ts.mid
  .
  (expr) @constant.ts.close
  (#match? @constant.ts.open "^[<\\[][0-9]{4}-[0-9]{2}-[0-9]{2}$")
  (#match? @constant.ts.mid "^[^<>\\[\\]]+$")
  (#match? @constant.ts.close "^[^<>\\[\\]]+[>\\]][.,;:!?)]?$"))

(drawer
  (contents
    (expr) @constant.ts.open
    .
    (expr) @constant.ts.mid
    .
    (expr) @constant.ts.close
    (#match? @constant.ts.open "^[<\\[][0-9]{4}-[0-9]{2}-[0-9]{2}$")
    (#match? @constant.ts.mid "^[^<>\\[\\]]+$")
    (#match? @constant.ts.close "^[^<>\\[\\]]+[>\\]][.,;:!?)]?$")))
