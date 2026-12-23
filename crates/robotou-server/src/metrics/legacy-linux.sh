# Read-only fallback for old Linux servers without the workspace_metrics RPC.
# The workspace is the process cwd. No host path is interpolated in this script.
export LC_ALL=C PATH=/usr/bin:/bin
df -Pk . 2>/dev/null | awk 'NR==2 {for(i=5;i<=NF;i++) if ($i ~ /^[0-9]+%$/) {print "disk", $(i-3), $(i-2), $(i-1); exit}}'
for dir in /sys/class/hwmon/hwmon*; do
    [ -r "$dir/name" ] || continue
    read -r chip < "$dir/name" || continue
    case "$chip" in coretemp|k10temp|k8temp|zenpower|cpu_thermal|cpu-thermal|peci_cputemp) ;; *) continue ;; esac
    for file in "$dir"/temp*_input; do
        [ -r "$file" ] || continue
        label=
        name=${file%_input}_label
        if [ -r "$name" ]; then read -r label < "$name"; fi
        case "$label" in
            "Package id"*|Tdie|Package|Die) kind=package ;;
            ""|Tctl|Core*|Tccd*|CPU*) kind=core ;;
            *) continue ;;
        esac
        read -r value < "$file" && printf '%s %s\n' "$kind" "$value"
    done
done
for dir in /sys/class/thermal/thermal_zone*; do
    [ -r "$dir/type" ] && [ -r "$dir/temp" ] || continue
    read -r chip < "$dir/type" || continue
    case "$chip" in
        x86_pkg_temp|cpu-thermal*|cpu_thermal*|cpu[0-9]-thermal*|cpu[0-9]_thermal*|cpu-big-*|cpu-little-*)
            read -r value < "$dir/temp" && printf 'zone %s\n' "$value" ;;
    esac
done
exit 0
