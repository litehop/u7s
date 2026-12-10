# Lists every built-in object field Kubernetes' OpenAPI schema types as a map
# (`additionalProperties`, e.g. labels, ConfigMap data; atomic maps are leaves, not listed), as
# "<apiVersion> <Kind> <dotted path>" with list items transparent. Input: swagger.json.
. as $root
| def deref:
    if has("$ref") then $root.definitions[(.["$ref"] | sub("#/definitions/"; ""))] + del(.["$ref"])
    elif has("allOf") then (.allOf[0] | deref) + del(.allOf)
    else . end;
  def refname: (.["$ref"] // .allOf[0]["$ref"] // "") | sub("#/definitions/"; "");
  def join($p; $k): if $p == "" then $k else $p + "." + $k end;
  def maps($n; $path; $seen):
    ($n | deref) as $d
    | ($n | refname) as $ref
    | if $ref != "" and ($seen | index($ref)) then empty else
        ($seen + [$ref]) as $s2
        | (if $d.additionalProperties and ($d.properties | not)
              and ($d["x-kubernetes-map-type"] != "atomic" and $n["x-kubernetes-map-type"] != "atomic")
            then $path else empty end),
          (if $d.properties then $d.properties | to_entries[] | maps(.value; join($path; .key); $s2) else empty end),
          (if $d.items then maps($d.items; $path; $s2) else empty end),
          (if ($d.additionalProperties | type) == "object" then maps($d.additionalProperties; join($path; "*"); $s2) else empty end)
      end;
  .definitions | to_entries[]
  | select(.value["x-kubernetes-group-version-kind"])
  | .key as $k
  | .value["x-kubernetes-group-version-kind"][0] as $g
  | select($k | test("List$") | not)
  | ($root | maps({"$ref": ("#/definitions/" + $k)}; ""; []))
  | select(. != "")
  | "\(if $g.group == "" then "" else $g.group + "/" end)\($g.version) \($g.kind) \(.)"
