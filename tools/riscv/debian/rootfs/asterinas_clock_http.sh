#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
#
# Correct the guest clock from an HTTP `Date:` header.
#
# The board has no RTC, and the campus portal drops NTP: measured 2026-11-21,
# systemd-timesyncd timed out against every server it was configured with
# while plain HTTP kept working. A wrong clock is not cosmetic -- every
# certificate then reads "not yet valid" and the first page of the desktop
# fails although the network is fine.
#
# Plain HTTP is used on purpose: it needs no certificate, so it still answers
# while the clock is wrong, and it is the one thing the portal's interception
# page serves before the address is authenticated.

set -eu

readonly CMDLINE_FILE="${ASTERINAS_CMDLINE_FILE:-/proc/cmdline}"
readonly BUILD_TIME_FILE="${ASTERINAS_BUILD_TIME_FILE:-/etc/asterinas-build-time}"
readonly LAST_TIME_FILE="${ASTERINAS_LAST_TIME_FILE:-/var/lib/asterinas/last-time}"
readonly HTTP_COMMAND="${ASTERINAS_HTTP_COMMAND:-/usr/bin/curl}"
readonly DATE_COMMAND="${ASTERINAS_DATE_COMMAND:-/bin/date}"
# Moving the clock by less than this is not worth a step; the persist timer
# records the result either way.
readonly MINIMUM_DELTA_SECONDS="${ASTERINAS_CLOCK_HTTP_MINIMUM_DELTA:-30}"
readonly REQUEST_TIMEOUT_SECONDS="${ASTERINAS_CLOCK_HTTP_TIMEOUT:-6}"
# Anything past 2100 is a broken server, not a time.
readonly SANITY_UPPER=4102444800

# A source the portal cannot block: the gateway answers its interception page
# by address and needs no name resolution, so it is tried first. The DNS
# servers are reachable by address for the same reason; the last entry proves
# the authenticated Internet path.
print_candidate_urls() {
    gateway=""
    if [ -r "$CMDLINE_FILE" ]; then
        for token in $(cat "$CMDLINE_FILE"); do
            case "$token" in
                asterinas.net=*)
                    value="${token#asterinas.net=}"
                    gateway="${value##*,}"
                    ;;
            esac
        done
    fi
    if [ -n "$gateway" ]; then
        printf 'http://%s/\n' "$gateway"
    fi
    printf '%s\n' 'http://114.114.114.114/' 'http://223.5.5.5/'
    printf '%s\n' 'http://www.baidu.com/'
}

# The header value, or nothing when this response has no Date.
read_date_header() {
    "$HTTP_COMMAND" --head --silent --max-time "$REQUEST_TIMEOUT_SECONDS" \
        "$1" 2>/dev/null |
        sed -n 's/^[Dd][Aa][Tt][Ee]:[[:space:]]*//p' |
        sed -n '1p' |
        tr -d '\r'
}

# Refuse a value that cannot be a real time: earlier than the image itself
# (a broken or hostile server must not drag the clock into the past) or past
# 2100.
accept_epoch() {
    candidate="$1"
    case "$candidate" in
        '' | *[!0-9]*) return 1 ;;
    esac
    [ "$candidate" -lt "$SANITY_UPPER" ] || return 1
    if [ -r "$BUILD_TIME_FILE" ]; then
        floor="$(cat "$BUILD_TIME_FILE" 2>/dev/null || true)"
        case "$floor" in
            '' | *[!0-9]*) floor=0 ;;
        esac
        [ "$candidate" -ge "$floor" ] || return 1
    fi
    return 0
}

# Absolute difference, since either side may be the later one.
seconds_between() {
    if [ "$1" -ge "$2" ]; then
        echo $(($1 - $2))
    else
        echo $(($2 - $1))
    fi
}

current="$("$DATE_COMMAND" +%s)"
observed_url=""
observed_epoch=""
for url in $(print_candidate_urls); do
    header="$(read_date_header "$url" || true)"
    if [ -z "$header" ]; then
        printf 'ASTERINAS_CLOCK_HTTP_NO_DATE url=%s\n' "$url"
        continue
    fi
    epoch="$("$DATE_COMMAND" --utc --date "$header" +%s 2>/dev/null || true)"
    if ! accept_epoch "$epoch"; then
        printf 'ASTERINAS_CLOCK_HTTP_REJECTED url=%s date=%s\n' "$url" "$header"
        continue
    fi
    observed_url="$url"
    observed_epoch="$epoch"
    break
done

if [ -z "$observed_url" ]; then
    printf 'ASTERINAS_CLOCK_HTTP_FAILED current=%s\n' "$current"
    exit 0
fi

delta="$(seconds_between "$current" "$observed_epoch")"
if [ "$delta" -le "$MINIMUM_DELTA_SECONDS" ]; then
    printf 'ASTERINAS_CLOCK_HTTP_SKIPPED url=%s current=%s http=%s delta=%s\n' \
        "$observed_url" "$current" "$observed_epoch" "$delta"
    exit 0
fi

"$DATE_COMMAND" --utc --set "@$observed_epoch"
printf 'ASTERINAS_CLOCK_HTTP_APPLIED url=%s current_before=%s http=%s delta=%s\n' \
    "$observed_url" "$current" "$observed_epoch" "$delta"

# Give the next boot this value immediately instead of waiting for the persist
# timer, which only runs five minutes after boot.
if [ -w "$(dirname "$LAST_TIME_FILE")" ] 2>/dev/null; then
    tmp=$(mktemp "$LAST_TIME_FILE.XXXXXXXX") || exit 0
    trap 'rm -f "$tmp"' EXIT
    printf '%s\n' "$observed_epoch" >"$tmp" && mv -f "$tmp" "$LAST_TIME_FILE"
fi
