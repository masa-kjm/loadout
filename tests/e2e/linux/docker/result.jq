length == 1 and (.[0] |
    .format_version == 1 and .run_id == $id and .scenario == $scenario and .mode == $mode
    and .requested_tag == $tag and .target == $target and .toolchain == $toolchain
    and .workspace == ("/work/" + $id)
    and (.guest_os | type == "string" and length > 0)
    and (.filesystem | type == "string" and length > 0)
    and (.result as $result | {success:0, assertion_failed:1, initialization_failed:2}[$result] == $status)
    and (.binary_version | type == "string")
    and (.baseline_version | type == "string")
    and (.result == "initialization_failed" or (
        (.binary_version | test("^loadout [0-9]+\\.[0-9]+\\.[0-9]+$"))
        and ($tag == "" or .binary_version == ("loadout " + ($tag | ltrimstr("v"))))
        and (.baseline_version == (if $scenario == "migration" then "loadout 0.10.4" else "" end))
    )))
