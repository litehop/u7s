# Lists every built-in object field Kubernetes' OpenAPI schema types as a map, atomic or not, as
# "<apiVersion> <Kind> <dotted path> <owning definition>" with list items transparent. The owning
# definition names the Go struct that declares the field, whose json tag decides `omitempty`.
# Input: swagger.json.
. as $root
| def deref:
    if has("$ref") then $root.definitions[(.["$ref"] | sub("#/definitions/"; ""))] + del(.["$ref"])
    elif has("allOf") then (.allOf[0] | deref) + del(.allOf)
    else . end;
  def refname: (.["$ref"] // .allOf[0]["$ref"] // "") | sub("#/definitions/"; "");
  def join($p; $k): if $p == "" then $k else $p + "." + $k end;
  def maps($n; $path; $seen; $owner):
    ($n | deref) as $d
    | ($n | refname) as $ref
    | if $ref != "" and ($seen | index($ref)) then empty else
        ($seen + [$ref]) as $s2
        | (if $d.additionalProperties and ($d.properties | not) then "\($path) \($owner)" else empty end),
          (if $d.properties then $d.properties | to_entries[] | maps(.value; join($path; .key); $s2; $ref) else empty end),
          (if $d.items then maps($d.items; $path; $s2; $owner) else empty end),
          (if ($d.additionalProperties | type) == "object" then maps($d.additionalProperties; join($path; "*"); $s2; $owner) else empty end)
      end;
  .definitions | to_entries[]
  | select(.value["x-kubernetes-group-version-kind"])
  | .key as $k
  | .value["x-kubernetes-group-version-kind"][0] as $g
  | select($k | test("List$") | not)
  | ($root | maps({"$ref": ("#/definitions/" + $k)}; ""; []; ""))
  | select(. != "" and (startswith(" ") | not))
  | "\(if $g.group == "" then "" else $g.group + "/" end)\($g.version) \($g.kind) \(.)"
