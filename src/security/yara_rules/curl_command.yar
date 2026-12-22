/*
 * SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
 *
 * Engine-only rule of the curl command analyzer (MIK-9712). The engine adds it
 * after the built-in rules, which it compiles verbatim and which stay the
 * floor; the public rule text in prompt_firewall.yar is unchanged.
 *
 * A cheap superset of "a curl command": the bytes curl with a backslash, quote
 * or backslash-newline between the letters, or curl.exe. The analyzer decides;
 * a hit alone is never reported.
 */

rule exfil_curl_command_candidate {
  meta:
    category = "exfiltration"
    severity = "critical"
    description = "candidate for the curl command analyzer"
  strings:
    $curl = /(^|[^A-Za-z0-9_-])c([\\'"]|\\\r?\n)*u([\\'"]|\\\r?\n)*r([\\'"]|\\\r?\n)*l/ nocase
  condition:
    $curl
}
