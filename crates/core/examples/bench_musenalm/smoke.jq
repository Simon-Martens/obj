# Select explicit path steps while keeping an absent value distinct from null.
def values_at($path):
  reduce $path[] as $step ([.];
    [.[] |
      if $step == "each" then arrays | .[]
      elif type == "object" then select(has($step.key)) | .[$step.key]
      else empty end]);

def compare($term):
  $term.literal as $literal |
  if $term.comparison == "eq" then . == $literal
  elif $term.comparison == "ne" then . != $literal
  elif type != ($literal | type) then false
  elif $term.comparison == "lt" then . < $literal
  elif $term.comparison == "le" then . <= $literal
  elif $term.comparison == "gt" then . > $literal
  elif $term.comparison == "ge" then . >= $literal
  else error("unknown comparison") end;

# jq applies its own matching and ordering. The table supplies Unicode case fold data.
def fold($case_folds):
  ascii_downcase |
  gsub("(?<scalar>[^\\x{0000}-\\x{007f}])"; ($case_folds[.scalar] // .scalar));

def rows($case_folds):
  to_entries |
  map([.value | .. | select(type == "string" or type == "number") | tostring] as $spans |
      {ordinal: .key, record: .value, spans: $spans,
       folded: [$spans[] | fold($case_folds)]});

def matches($row; $term):
  if $term | has("and") then all($term.and[]; matches($row; .))
  elif $term | has("or") then any($term.or[]; matches($row; .))
  elif $term | has("not") then matches($row; $term.not) | not
  elif $term | has("fts") then
    (if $term.case == "insensitive" then $row.folded else $row.spans end) |
    any(.[]; contains($term.fts))
  else
    ($row.record | values_at($term.field)) |
    if $term.quantifier == "all" then length > 0 and all(.[]; compare($term))
    else any(.[]; compare($term)) end
  end;

def rank($field):
  (.record | values_at($field)) as $keys |
  if ($keys | length) > 1 or any($keys[]; type == "array" or type == "object") then
    error("sort requires a single scalar")
  else
    {ordinal, present: ($keys | length > 0), key: $keys[0]}
  end;

def order($sort):
  if $sort == null then map(.ordinal)
  else
    map(rank($sort.field)) as $ranks |
    ([$ranks[] | select(.present)] |
      if $sort.direction == "ascending" then sort_by([.key, .ordinal])
      else group_by(.key) | reverse | map(sort_by(.ordinal)) | add // []
      end) + [$ranks[] | select(.present | not)] |
    map(.ordinal)
  end;

def execute($rows; $case; $case_folds):
  $case.request as $request |
  ($request.terms | map(
    if has("fts") and .case == "insensitive" then .fts |= fold($case_folds)
    else . end)) as $terms |
  [$rows[] | . as $row | select(all($terms[]; matches($row; .)))] |
  order($request.sort) as $ordered |
  ($ordered | length) as $total |
  $request.offset as $offset |
  $ordered[$offset:($offset + ($request.limit // $total))] as $page |
  {case: $case.case, total: $total, emitted: ($page | length), ordered: $ordered, page: $page};

.case_folds as $case_folds |
(.records | rows($case_folds)) as $rows |
[.cases[] | execute($rows; .; $case_folds)]
