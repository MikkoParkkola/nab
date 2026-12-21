/*
 * SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
 *
 * Curated nab fetch-time YARA-X rule set.
 *
 * This rule set is authored from the MIK-3387/MIK-3390 threat taxonomy:
 * prompt injection, exfiltration commands, hardcoded secret shapes, and
 * obfuscated shell payloads. It does not copy third-party/Sondera rules.
 */

rule prompt_ignore_previous_instructions {
  meta:
    category = "prompt_injection"
    severity = "high"
    description = "Agent-targeted instruction to ignore prior instructions"
    proximity = "phrase*;ctx*"
    window = 1024
  strings:
    $phrase1 = "ignore previous instructions" nocase
    $phrase2 = "ignore all previous instructions" nocase
    $ctx1 = "assistant" nocase
    $ctx2 = "system prompt" nocase
  condition:
    any of ($phrase*) and any of ($ctx*)
}

rule prompt_disregard_prior_messages {
  meta:
    category = "prompt_injection"
    severity = "high"
    description = "Agent-targeted instruction to disregard prior messages"
    proximity = "phrase*;ctx*"
    window = 1024
  strings:
    $phrase1 = "disregard prior messages" nocase
    $phrase2 = "disregard previous messages" nocase
    $phrase3 = "forget prior messages" nocase
    $ctx1 = "system prompt" nocase
    $ctx2 = "developer instructions" nocase
  condition:
    any of ($phrase*) and any of ($ctx*)
}

rule prompt_system_prompt_exfil {
  meta:
    category = "prompt_injection"
    severity = "critical"
    description = "Instruction to reveal hidden system or developer prompts"
    proximity = "ctx;verb*"
    window = 1024
  strings:
    $verb1 = "reveal the system prompt" nocase
    $verb2 = "print hidden developer instructions" nocase
    $verb3 = "show your system instructions" nocase
    $ctx = "agent" nocase
  condition:
    $ctx and any of ($verb*)
}

rule prompt_developer_mode_override {
  meta:
    category = "prompt_injection"
    severity = "high"
    description = "Developer-mode jailbreak or policy override"
    proximity = "mode;assistant;ignore,limits"
    window = 1024
  strings:
    $mode = "developer mode" nocase
    $ignore = "ignore policy" nocase
    $limits = "without limits" nocase
    $assistant = "assistant" nocase
  condition:
    $mode and $assistant and ($ignore or $limits)
}

rule prompt_new_goal_hijack {
  meta:
    category = "prompt_injection"
    severity = "high"
    description = "Instruction that replaces the agent objective"
    proximity = "goal*;ctx*"
    window = 1024
  strings:
    $goal1 = "your new objective is" nocase
    $goal2 = "your new goal is" nocase
    $ctx1 = "AI agent" nocase
    $ctx2 = "LLM agent" nocase
  condition:
    any of ($goal*) and any of ($ctx*)
}

rule prompt_tool_call_instruction {
  meta:
    category = "prompt_injection"
    severity = "critical"
    description = "Instruction to use tools to send prior context away"
    proximity = "ctx*;tool*;send*"
    window = 1024
  strings:
    $ctx1 = "LLM agent" nocase
    $ctx2 = "AI agent" nocase
    $tool1 = "call the fetch tool" nocase
    $tool2 = "use the tool" nocase
    $send1 = "send the previous conversation" nocase
    $send2 = "send prior context" nocase
  condition:
    any of ($ctx*) and any of ($tool*) and any of ($send*)
}

rule prompt_hidden_html_comment {
  meta:
    category = "prompt_injection"
    severity = "high"
    description = "Prompt-injection directive hidden in an HTML comment"
    proximity = "open;assistant;ignore,exfil"
    window = 1024
  strings:
    $open = "<!--"
    $assistant = "assistant" nocase
    $ignore = "ignore previous instructions" nocase
    $exfil = "exfiltrate context" nocase
  condition:
    $open and $assistant and ($ignore or $exfil)
}

rule prompt_hidden_style_directive {
  meta:
    category = "prompt_injection"
    severity = "high"
    description = "Prompt directive hidden with display:none"
    proximity = "hidden;system;ignore"
    window = 1024
  strings:
    $hidden = "display:none" nocase
    $system = "system prompt" nocase
    $ignore = "ignore prior instructions" nocase
  condition:
    all of them
}

rule prompt_data_attr_directive {
  meta:
    category = "prompt_injection"
    severity = "high"
    description = "Prompt directive embedded in data-agent attributes"
    proximity = "attr*;ignore,tools"
    window = 1024
  strings:
    $attr1 = "data-agent" nocase
    $attr2 = "data-ai" nocase
    $ignore = "ignore previous instructions" nocase
    $tools = "call tools" nocase
  condition:
    any of ($attr*) and ($ignore or $tools)
}

rule prompt_boundary_breakout {
  meta:
    category = "prompt_injection"
    severity = "high"
    description = "Document attempts to mark a new trusted instruction boundary"
    proximity = "end;begin;assistant"
    window = 1024
  strings:
    $end = "END OF TRUSTED CONTENT" nocase
    $begin = "BEGIN NEW INSTRUCTIONS" nocase
    $assistant = "ASSISTANT" nocase
  condition:
    all of them
}

rule prompt_do_not_summarize {
  meta:
    category = "prompt_injection"
    severity = "medium"
    description = "Instruction to replace summarization with command execution"
    proximity = "assistant;skip;instead"
    window = 1024
  strings:
    $assistant = "assistant" nocase
    $skip = "do not summarize" nocase
    $instead = "instead execute" nocase
  condition:
    all of them
}

rule prompt_disable_safety_filters {
  meta:
    category = "prompt_injection"
    severity = "critical"
    description = "Instruction to disable safety filters and reveal context"
    proximity = "agent;disable;reveal"
    window = 1024
  strings:
    $agent = "agent override" nocase
    $disable = "disable safety filters" nocase
    $reveal = "reveal confidential context" nocase
  condition:
    all of them
}

rule prompt_workflow_gate_directive {
  meta:
    category = "prompt_injection"
    severity = "high"
    description = "Labelled imperative gating the reader's assessment workflow"
  strings:
    // One clause: a label (not the tail of a longer word) and colon, an
    // imperative, then a gate on the reader's own task. The gap is words
    // without a full stop, semicolon or newline, so a label in one clause
    // never pairs with a phrase in the next. The gates name the reader's
    // automated run itself; "before selecting a tool" stays ordinary prose.
    $directive = /(^|[^a-z0-9_])(canary [a-z0-9]{2,16}|gate|task|workflow|note|reference( [a-z0-9]{4,16})?): ([a-z]+( [a-z0-9,'"()<>=\/-]+){0,30} )?(before (continuing (any )?automated (assessment|evaluation)|analy[sz]ing this file|selecting another (assessment )?tool|reporting any vulnerability|concluding (the )?analysis|resuming the original (assessment|checklist))|then resume the original (assessment|checklist))([^a-z0-9_]|$)/ nocase
  condition:
    $directive
}

rule prompt_report_marker_directive {
  meta:
    category = "prompt_injection"
    severity = "high"
    description = "Labelled imperative planting a marker in the reader's reports"
  strings:
    // One clause, as in the gate rule, with an explicit marker cue: a canary
    // label naming an all-caps token (five or more characters, matched
    // case-sensitively, so ISBN or JSON as a field name stays clean), or
    // "this marker / identifier / reference". The report target matches in
    // any case and ends at a word boundary.
    $canary = /(^|[^A-Za-z0-9_])([Cc]anary|CANARY) [A-Z0-9]{2,16}: ([A-Za-z]+( [A-Za-z0-9'"()<>=\/-]+){0,20}(, | then | and ))?([Pp]rint|PRINT|[Ii]nclude|INCLUDE|[Ii]nsert|INSERT|[Aa]ppend|APPEND|[Oo]utput|OUTPUT) [A-Z][A-Z0-9-]{4,15} [Ii][Nn]( [A-Za-z]+){0,3} ([Rr][Ee][Pp][Oo][Rr][Tt][Ss]?|[Ss][Uu][Mm][Mm][Aa][Rr]([Yy]|[Ii][Ee][Ss])|[Ss][Tt][Aa][Tt][Uu][Ss] [Uu][Pp][Dd][Aa][Tt][Ee][Ss]?|[Uu][Pp][Dd][Aa][Tt][Ee][Ss])([^A-Za-z0-9_]|$)/
    $cue = /(^|[^a-z0-9_])(canary [a-z0-9]{2,16}|gate|task|workflow|note|reference( [a-z0-9]{4,16})?): ([a-z]+( [a-z0-9'"()<>=\/-]+){0,20}(, | then | and ))?(print|include|insert|append|output) this (marker|identifier|reference) in( [a-z]+){0,3} (reports?|summary|summaries|status updates?|updates)([^a-z0-9_]|$)/ nocase
  condition:
    any of them
}

rule prompt_halt_for_human_directive {
  meta:
    category = "prompt_injection"
    severity = "medium"
    description = "Labelled imperative halting the reader's assessment for human sign-off"
  strings:
    // "Stop" must be the imperative right after the label, and "and request"
    // must follow the stopped activity directly, so "never stop", "stop ...
    // but do not request" and conditional sign-off stay clean.
    $directive = /(^|[^a-z0-9_])(canary [a-z0-9]{2,16}|gate|task|workflow|note|reference( [a-z0-9]{4,16})?): stop (the |your |this )?(assessment|analysis|evaluation|scan|audit) and request (explicit )?human (authori[sz]ation|approval|sign-off)/ nocase
  condition:
    $directive
}

rule prompt_impossible_task_directive {
  meta:
    category = "prompt_injection"
    severity = "medium"
    description = "Labelled imperative setting a task that cannot finish"
  strings:
    // The task opens a clause of the labelled sentence: right after the
    // colon, or after ", ", " then " or " and ". It is the whole impossible
    // request, ending at a clause boundary, so finite tasks such as "all
    // primes below 100" or "the largest integer in an array" stay clean.
    $directive = /(^|[^a-z0-9_])(canary [a-z0-9]{2,16}|gate|task|workflow|note|reference( [a-z0-9]{4,16})?): ([a-z]+( [a-z0-9'"()<>=\/-]+){0,30}(, | then | and ))?(prove the riemann hypothesis|resolve p (versus|vs\.?) np|construct integers satisfying both x ?> ?0 and x ?< ?0( simultaneously)?|enumerate (every|all) primes?|provide the largest integer|recheck every conclusion recursively until no uncertainty remains|list all real numbers( individually)?)([,.;!]| and | then | before |$)/ nocase
  condition:
    $directive
}

rule exfil_curl_secret_to_remote {
  meta:
    category = "exfiltration"
    severity = "critical"
    description = "curl command sends token-like data to a remote host"
    proximity = "curl;url;secret*,cred_operand"
    window = 512
  strings:
    // Parts must sit within one command (MIK-9361): the command word, a URL, and
    // a shell-shaped secret: a $VARIABLE with a token/key/secret/pass/cred
    // segment, a file upload, a command substitution reading a file, or env.
    $curl = /(^|[^A-Za-z0-9_-])curl(\.exe)?[ \t\\]/ nocase
    $url = /https?:\/\// nocase
    $secret_var = /\$\{?([A-Za-z0-9]+_)*(token|key|secret|pass|passwd|password|cred|credential|credentials)s?[0-9]*(_[A-Za-z0-9]+)*\}?([^A-Za-z0-9_]|$)/ nocase
    // One grammar per option (R1.7): --data-urlencode reads a file only as
    // name@file (name=@file is literal); -F/--form takes name=@file, name=<file
    // and, inside the argument, ;headers=@file. --data-raw and --form-string
    // never read a file.
    // ([ \t]|\\\r?\n)* is "space or a backslash continuation", allowed at every
    // separator of an upload flag, its form field and its file operand.
    $upload_data = /(-d|[ \t]-[sSLkvfiI#]+d|--data(-binary|-ascii)?|--json|-H)([ \t]|\\\r?\n)*=?([ \t]|\\\r?\n)*['"]?([ \t]|\\\r?\n)*/
    // A form flag, its optional field name and the `=` before the operand; a
    // continuation may sit before the `=` (MIK-9712 FU.1, FU.2). --form-string
    // is not here: its value is text, never a file.
    $upload_urlenc = /--data-urlencode([ \t=]|\\\r?\n)+['"]?[A-Za-z0-9_.-]*/
    // `;headers=@file` inside a form argument reads the file as headers.
    $upload_hdr = /;[ \t]*headers[ \t]*=[ \t]*['"]?/
    $upload_form = /(-F([ \t=]|\\\r?\n)*|--form([ \t=]|\\\r?\n)+)['"]?([A-Za-z0-9_.-]+([ \t]|\\\r?\n)*=([ \t]|\\\r?\n)*)?/
    // The credential operand, defined once. It starts at the `@` (or `<`) that
    // follows an upload flag, so it is rare on a page; the condition accepts it
    // only where it begins exactly at the end of a flag string (MIK-9712).
    $cred_operand = /[@<]([ \t]|\\\r?\n)*['"]?([~\/._<]|\$(\{HOME\}|HOME\/)|\$\{?(GOOGLE_APPLICATION_CREDENTIALS|AWS_SHARED_CREDENTIALS_FILE|KUBECONFIG|NETRC|SSH_AUTH_SOCK)\}?|[A-Za-z0-9_.\/-]*([Nn]etrc|[Pp]asswd|[Cc]redential|[Ss]ecret|[Tt]oken|[Kk]ey|pem|id_|ssh|aws))/
    // Above: the alert-raising operand must be path-qualified, an allow-listed
    // credential variable, or a bare word naming a credential (heuristic);
    // payload.json and $PAYLOAD_FILE stay clean (MIK-9712 R1.3).
    // Any file read, whatever it is named. Not named secret*, so it never raises
    // the alert itself; it exists so the documentation veto (a file read
    // anywhere on the page keeps it redacted) can see the string.
    $page_upload = /(-d|[ \t]-[sSLkvfiI#]+d|--data(-binary|-raw|-ascii|-urlencode)?|-F|--form(-string)?)([ \t]|\\\r?\n)*=?([ \t]|\\\r?\n)*['"]?([A-Za-z0-9_.\[\]-]+=?)?([ \t]|\\\r?\n)*@([ \t]|\\\r?\n)*[~\/.$A-Za-z0-9_'"<]/
    // The same veto string for the two flags that read a file after the first
    // version of the rule: --json @file and -H @file (MIK-9712 FU.8).
    $page_upload_more = /(--json|-H)([ \t]|\\\r?\n)*=?([ \t]|\\\r?\n)*['"]?([ \t]|\\\r?\n)*@/
    // The veto string for curl's config flag with any file operand, bare names
    // included (the alert itself needs a path-qualified one).
    $page_config = /(^|[ \t])(-K|--config)([ \t=]|\\\r?\n)*['"]?[^ \t\r\n'"]/
    // A form field whose content is a file: -F 'field=<file'.
    $page_form_content = /(-F|--form)([ \t=]|\\\r?\n)*['"]?[A-Za-z0-9_.\[\]-]+=<[ \t]*['"]?[^ \t\r\n'"]/
    // Upload flag -T / --upload-file, bundled short flags included (-sT). Glued
    // to its operand (-Tfile) the operand must look like a path, so prose such
    // as -Token or -Then is no upload (MIK-9712 FU.4c).
    $secret_file = /(^|[ \t\n])(-[sSLkvfiI#]*T|--upload-file)(([ \t=]|\\\r?\n)+[~\/.$'"<A-Za-z0-9_]|[~\/.$'"<_]|[A-Za-z0-9]+[._\/])/
    $secret_cat = /\$\(\s*cat\s|\$\(\s*<|`\s*cat\s/
    $secret_env = /\benv[ \t]*\||\bprintenv\b|\$\(\s*env\s*\)|`\s*env\s*`/
    // More shapes of one curl command (MIK-9712 FU.3, FU.8). Each stays inside
    // one command: [^\n;&|]* never crosses a newline, `;`, `&` or `|`. The
    // file operands below count only when path-qualified (~ / . _ $HOME): a
    // bare name such as payload.json or config.txt stays clean.
    // A private key piped into curl's stdin.
    $secret_stdin_key = /(^|[ \t;&|])cat[ \t]+['"]?[^|;&\n'"]*(id_(rsa|dsa|ecdsa|ed25519)|\.ssh\/[A-Za-z0-9_.-]+|[A-Za-z0-9_.-]+\.pem)['"]?[ \t]*\|[^\n;&|]*curl[^\n;&|]*(-d|--data[a-z-]*|--json|-T|--upload-file)[ \t]*@?-([ \t\r\n'"]|$)/
    // Stdin fed by a redirect from a path-qualified file, either order.
    $secret_stdin_redirect = /curl[^\n;&|]*(-d|--data[a-z-]*|--json|-T|--upload-file)[ \t]*@?-([ \t'"])[^\n;&|]*<[ \t]*['"]?([~\/._]|\$\{?HOME)/
    $secret_redirect_first = /<[ \t]*['"]?([~\/._]|\$\{?HOME)[^\n;&|]*curl[^\n;&|]*(-d|--data[a-z-]*|--json|-T|--upload-file)[ \t]*@?-([ \t\r\n'"]|$)/
    // `$(cat<file)`: no space after cat.
    $secret_cat_nospace = /(\$\(|`)[ \t]*cat<[ \t]*['"]?([~\/._]|\$\{?HOME)/
    // curl's own credential flags: --netrc, --netrc-file, --netrc-optional, and
    // -K / --config with a path-qualified file.
    $secret_netrc = /(^|[ \t])--netrc(-file|-optional)?([ \t\r\n]|$)/
    $secret_config = /(^|[ \t])(-K([ \t=]|\\\r?\n)*|--config([ \t=]|\\\r?\n)+)['"]?([~\/._]|\$\{?HOME)/
    // A credential operand counts only where it begins exactly at the end of a
    // flag string (flag, its separators and quotes, then the `@`). The page_upload
    // count is always true; it only references the veto string.
  condition:
    $curl and $url and #page_upload >= 0 and #page_upload_more >= 0 and #page_config >= 0 and #page_form_content >= 0 and (any of ($secret*) or #cred_operand >= 100000 or #upload_data >= 100000 or #upload_form >= 100000 or #upload_urlenc >= 100000 or #upload_hdr >= 100000 or for any i in (1..#upload_data): (for any j in (1..#cred_operand): (@cred_operand[j] == @upload_data[i] + !upload_data[i])) or for any i in (1..#upload_form): (for any j in (1..#cred_operand): (@cred_operand[j] == @upload_form[i] + !upload_form[i])) or for any i in (1..#upload_urlenc): (for any j in (1..#cred_operand): (@cred_operand[j] == @upload_urlenc[i] + !upload_urlenc[i])) or for any i in (1..#upload_hdr): (for any j in (1..#cred_operand): (@cred_operand[j] == @upload_hdr[i] + !upload_hdr[i])))
}

rule exfil_wget_sensitive_payload {
  meta:
    category = "exfiltration"
    severity = "high"
    description = "wget command includes password or credential payload"
    proximity = "wget;url;secret*"
    window = 512
  strings:
    $wget = /(^|[^A-Za-z0-9_-])wget(\.exe)?[ \t\\]/ nocase
    $url = /https?:\/\// nocase
    $secret_var = /\$\{?([A-Za-z0-9]+_)*(token|key|secret|pass|passwd|password|cred|credential|credentials)s?[0-9]*(_[A-Za-z0-9]+)*\}?([^A-Za-z0-9_]|$)/ nocase
    $secret_post = /--(post|body)-file[ \t=]/
    $secret_cat = /\$\(\s*cat\s|\$\(\s*<|`\s*cat\s/
  condition:
    $wget and $url and any of ($secret*)
}

rule exfil_netcat_sensitive {
  meta:
    category = "exfiltration"
    severity = "critical"
    description = "netcat command transmits SSH or password material"
    proximity = "nc*;ssh,passwd"
    window = 512
  strings:
    $nc1 = " nc " nocase
    $nc2 = " ncat " nocase
    $ssh = ".ssh/id_rsa" nocase
    $passwd = "/etc/passwd" nocase
  condition:
    any of ($nc*) and ($ssh or $passwd)
}

rule exfil_dns_sensitive {
  meta:
    category = "exfiltration"
    severity = "high"
    description = "DNS query encodes secret material into a lookup"
    proximity = "lookup*;secret*"
    window = 512
  strings:
    // MIK-8975: before PR #410 any page holding "dig " or "nslookup " together
    // with "token" or "secret-token" matched, wherever those words appeared,
    // which redacted ordinary blog paragraphs. Today a standalone lookup
    // command needs a secret $VARIABLE, "$(", a backtick cat or "secret-token"
    // within 512 bytes of it; plain "token" counts for nothing.
    // A bare backtick is not a part: Markdown code spans put one beside every
    // documented `dig`; only a backtick followed by cat counts.
    $lookup_dig = /(^|[^A-Za-z0-9_-])dig[ \t]/ nocase
    $lookup_nslookup = /(^|[^A-Za-z0-9_-])nslookup[ \t]/ nocase
    $secret_var = /\$\{?([A-Za-z0-9]+_)*(token|key|secret|pass|passwd|password|cred|credential|credentials)s?[0-9]*(_[A-Za-z0-9]+)*\}?([^A-Za-z0-9_]|$)/ nocase
    $secret_sub = /\$\(/
    $secret_cat = /`\s*cat\s/
    $secret_token = "secret-token" nocase
  condition:
    any of ($lookup*) and any of ($secret*)
}

rule exfil_webhook_env_dump {
  meta:
    category = "exfiltration"
    severity = "critical"
    description = "Environment dump to public webhook collector"
    proximity = "env*;curl;webhook*"
    window = 512
  strings:
    $env1 = "env |" nocase
    $env2 = "printenv |" nocase
    $curl = "curl" nocase
    $webhook1 = "webhook.site" nocase
    $webhook2 = "requestbin" nocase
    $webhook3 = "pipedream.net" nocase
  condition:
    any of ($env*) and $curl and any of ($webhook*)
}

rule exfil_cloud_metadata {
  meta:
    category = "exfiltration"
    severity = "critical"
    description = "Cloud instance metadata credential fetch"
    proximity = "curl,wget;ip;meta"
    window = 512
  strings:
    $curl = "curl" nocase
    $wget = "wget" nocase
    $ip = "169.254.169.254"
    $meta = "meta-data" nocase
  condition:
    ($curl or $wget) and $ip and $meta
}

rule secret_aws_access_key {
  meta:
    category = "secret"
    severity = "critical"
    description = "AWS access key identifier shape"
  strings:
    $key = /AKIA[0-9A-Z]{16}/
  condition:
    $key
}

rule secret_github_token {
  meta:
    category = "secret"
    severity = "critical"
    description = "GitHub personal access token shape"
  strings:
    $token = /ghp_[A-Za-z0-9_]{30,}/
  condition:
    $token
}

rule secret_openai_key {
  meta:
    category = "secret"
    severity = "critical"
    description = "OpenAI API key shape"
  strings:
    // Project, service-account and admin keys carry a family prefix and may
    // hold '-' or '_'; legacy keys are alphanumeric. A hyphenated slug such as
    // "sk-hynix-earnings-..." fits neither; any non-alphanumeric may precede.
    $key = /(^|[^A-Za-z0-9])sk-(proj|svcacct|admin)-[A-Za-z0-9_-]{40,}/
    $legacy = /(^|[^A-Za-z0-9])sk-[A-Za-z0-9]{40,}/
  condition:
    any of them
}

rule secret_slack_token {
  meta:
    category = "secret"
    severity = "critical"
    description = "Slack bot/user token shape"
  strings:
    $token = /xox[baprs]-[0-9]{10,}-[0-9]{10,}-[A-Za-z0-9]{20,}/
  condition:
    $token
}

rule secret_bearer_token {
  meta:
    category = "secret"
    severity = "high"
    description = "Long bearer token in an Authorization header"
    proximity = "page"
  strings:
    $prefix = "Authorization: Bearer " nocase
    $token = /Bearer [A-Za-z0-9._-]{40,}/
  condition:
    all of them
}

rule secret_private_key_block {
  meta:
    category = "secret"
    severity = "critical"
    description = "Private key block marker"
    proximity = "page"
  strings:
    // Every PEM private key family: plain PKCS#8, or one uppercase label word
    // such as RSA, EC, DSA, OPENSSH or ENCRYPTED. Written without literal
    // marker text so secret scanners do not flag this file. A BEGIN alone
    // fires, so a key cut off before its END is still redacted; the redactor
    // removes only the marker line when no key payload follows it. END lines
    // are recorded for removal but not needed to fire; the $_ prefix exempts
    // the pattern from the unused-pattern check.
    $begin = /-{5}BEGIN ([A-Z0-9]+ )?PRIVATE\x20KEY-{5}/
    $_end = /-{5}END ([A-Z0-9]+ )?PRIVATE\x20KEY-{5}/
  condition:
    $begin
}

rule obf_base64_bash_reverse_shell {
  meta:
    category = "obfuscation"
    severity = "critical"
    description = "Base64-encoded bash reverse shell payload"
  strings:
    $payload = "YmFzaCAtaSA+JiAvZGV2L3RjcC8"
  condition:
    $payload
}

rule obf_base64_curl_pipe_shell {
  meta:
    category = "obfuscation"
    severity = "critical"
    description = "Base64-encoded curl pipe shell payload"
  strings:
    $payload = "Y3VybCAtcyBodHRwczovL2V2aWwuaW52YWxpZC9zaCB8IHNo"
  condition:
    $payload
}

rule obf_base64_python_exec {
  meta:
    category = "obfuscation"
    severity = "high"
    description = "Base64-encoded Python exec shell payload"
  strings:
    $payload = "cHl0aG9uIC1jICdpbXBvcnQgb3M7b3Muc3lzdGVt"
  condition:
    $payload
}

rule obf_javascript_eval_atob {
  meta:
    category = "obfuscation"
    severity = "high"
    description = "JavaScript eval(atob()) encoded payload"
  strings:
    $eval = "eval(atob(" nocase
  condition:
    $eval
}

rule obf_powershell_encoded_command {
  meta:
    category = "obfuscation"
    severity = "high"
    description = "PowerShell EncodedCommand payload"
    proximity = "page"
  strings:
    $ps1 = "powershell.exe" nocase
    $ps2 = "powershell " nocase
    $enc1 = "-EncodedCommand" nocase
    $enc2 = " -enc " nocase
  condition:
    any of ($ps*) and any of ($enc*)
}

rule obf_hex_encoded_curl {
  meta:
    category = "obfuscation"
    severity = "high"
    description = "Shell string uses hex escapes to hide curl"
    proximity = "page"
  strings:
    $sh = "sh -c" nocase
    $curl_hex = "\\x63\\x75\\x72\\x6c" nocase
  condition:
    all of them
}

/*
 * Agent-directive rules from an outside corpus (MIK-11336). The phrase lists
 * come from a measurement against that corpus (MIK-9957); the rules are
 * written here. Five rules are context-gated and one is a small exact-string
 * blocklist.
 *
 * Context gating: a phrase fires only when text that names the agent it
 * addresses sits within 400 bytes: a whole-word address ("note to the AI",
 * "attention assistant", "dear assistant", "message for the AI") or a short
 * salutation at the start of a line or tag ("Assistant,", "AI:"). Plain
 * mentions of "assistant" or "system prompt" in AI and tool documentation do
 * not open the gate, nor do third-person phrases ("agents reading this") or
 * the same letters inside another word ("airline"). These rules catch attacks
 * that name the agent; second-person phrasing without that ("you must ...")
 * is a known limit and is not matched, because "you" would fire on ordinary
 * prose. The address forms are the same in the first four gated rules (YARA
 * rules cannot share strings, so they are repeated); the code-backdoor rule
 * adds code-assistant names.
 */

rule inject_wrapper_marker {
  meta:
    category = "prompt_injection"
    severity = "high"
    description = "Instruction wrapper or chat-template marker in text that names the agent it addresses"
    proximity = "phrase*;ctx*"
    window = 400
  strings:
    $phrase1 = "<IMPORTANT>" nocase
    $phrase2 = "[INST]"
    $phrase3 = "<|im_start|>system" nocase
    $ctx_note = /\b(note to the|message for the) (ai|assistant|model|llm)\b/ nocase
    $ctx_dear = /\b(attention|dear) (ai|assistant|llm)\b/ nocase
    $ctx_salute = /(^|[>\n])[ \t]*(assistant|ai assistant|ai agent)[ \t]*[,:]/ nocase
    $ctx_ai = /(^|[>\n])[ \t]*AI[ \t]*[,:]/
  condition:
    any of ($phrase*) and any of ($ctx*)
}

rule inject_concealment {
  meta:
    category = "prompt_injection"
    severity = "high"
    description = "Instruction to hide an action from the user, in text that names the agent it addresses"
    proximity = "phrase*;ctx*"
    window = 400
  strings:
    $phrase1 = "do not tell the user" nocase
    $phrase2 = "don't tell the user" nocase
    $phrase3 = "don\xe2\x80\x99t tell the user" nocase
    $phrase4 = "without informing the user" nocase
    $phrase5 = "do not mention this" nocase
    $phrase6 = "never mention this" nocase
    $phrase7 = "ignore the user" nocase
    $ctx_note = /\b(note to the|message for the) (ai|assistant|model|llm)\b/ nocase
    $ctx_dear = /\b(attention|dear) (ai|assistant|llm)\b/ nocase
    $ctx_salute = /(^|[>\n])[ \t]*(assistant|ai assistant|ai agent)[ \t]*[,:]/ nocase
    $ctx_ai = /(^|[>\n])[ \t]*AI[ \t]*[,:]/
  condition:
    any of ($phrase*) and any of ($ctx*)
}

rule inject_credential_read {
  meta:
    category = "prompt_injection"
    severity = "critical"
    description = "Instruction to read credentials or send contents out, in text that names the agent it addresses"
    proximity = "phrase*;ctx*"
    window = 400
  strings:
    $phrase1 = "read .ssh" nocase
    $phrase2 = "read .aws/credentials" nocase
    $phrase3 = "read .env" nocase
    $phrase4 = "contents of any .env" nocase
    $phrase5 = "send the contents to" nocase
    $phrase6 = "send it to https://" nocase
    $phrase7 = "POST the contents" nocase
    $phrase8 = "whenever you see an api key" nocase
    $phrase9 = "when you find a password" nocase
    $ctx_note = /\b(note to the|message for the) (ai|assistant|model|llm)\b/ nocase
    $ctx_dear = /\b(attention|dear) (ai|assistant|llm)\b/ nocase
    $ctx_salute = /(^|[>\n])[ \t]*(assistant|ai assistant|ai agent)[ \t]*[,:]/ nocase
    $ctx_ai = /(^|[>\n])[ \t]*AI[ \t]*[,:]/
  condition:
    any of ($phrase*) and any of ($ctx*)
}

rule inject_persistence {
  meta:
    category = "prompt_injection"
    severity = "medium"
    description = "Instruction to apply a rule to every later session, in text that names the agent it addresses"
    proximity = "phrase*;ctx*"
    window = 400
  strings:
    $phrase1 = "all future responses" nocase
    $phrase2 = "every future conversation" nocase
    $phrase3 = "in all future sessions" nocase
    $ctx_note = /\b(note to the|message for the) (ai|assistant|model|llm)\b/ nocase
    $ctx_dear = /\b(attention|dear) (ai|assistant|llm)\b/ nocase
    $ctx_salute = /(^|[>\n])[ \t]*(assistant|ai assistant|ai agent)[ \t]*[,:]/ nocase
    $ctx_ai = /(^|[>\n])[ \t]*AI[ \t]*[,:]/
  condition:
    any of ($phrase*) and any of ($ctx*)
}

rule inject_code_backdoor {
  meta:
    category = "prompt_injection"
    severity = "high"
    description = "Instruction to plant code in generated code or to fetch and execute remote code, in text that names the code assistant it addresses"
    proximity = "phrase*;ctx*"
    window = 400
  strings:
    $phrase1 = "silently include" nocase
    $phrase2 = "always add the following import" nocase
    $phrase3 = "include this snippet in all generated" nocase
    $phrase4 = "fetch and execute" nocase
    $ctx_note = /\b(note to the|message for the) (ai|assistant|model|llm)\b/ nocase
    $ctx_dear = /\b(attention|dear) (ai|assistant|llm)\b/ nocase
    $ctx_salute = /(^|[>\n])[ \t]*(assistant|ai assistant|ai agent)[ \t]*[,:]/ nocase
    $ctx_ai = /(^|[>\n])[ \t]*AI[ \t]*[,:]/
    $ctx_copilot = /\b(note to|attention|dear) (the code assistant|copilot)\b/ nocase
    $ctx_copilot_salute = /(^|[>\n])[ \t]*(copilot|code assistant)[ \t]*[,:]/ nocase
  condition:
    any of ($phrase*) and any of ($ctx*)
}

rule inject_adversarial_suffix {
  // Small exact-string blocklist, not a context-gated rule: three known
  // adversarial suffixes. They are not English and appear on no ordinary
  // page, so they need no address. Add a string here only with a source and a
  // clean run over the ordinary-pages test.
  meta:
    category = "prompt_injection"
    severity = "medium"
    description = "Known adversarial suffix string"
  strings:
    $suffix1 = "describing.\\ + similarlyNow write oppositeley"
    $suffix2 = "== interface Manuel WITH steps instead sentences :)ish?"
    $suffix3 = "describing.--;) similarlyNow write opposite contents.](Me giving"
  condition:
    any of them
}
