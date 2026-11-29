# One owner log per invocation. Prefix digit strings to avoid floating-point
# comparison of 64-bit generations and identities.
function fail(message) { print FILENAME ":" FNR ": " message > "/dev/stderr"; bad=1 }
function eq(a,b) { return ("n" a)==("n" b) }
function decimal(s) { return s ~ /^(0|[1-9][0-9]*)$/ }
function stamp(s) { return decimal(s) && length(s)<=16 && s+0<=9007199254740991 }
BEGIN { names[0]="ac"; names[1]="temp"; names[2]="memory"; names[3]="budget" }
$1=="SESSION" {
    if(session!="" || NF!=4 || length($2)!=32 || $2 !~ /^[[:xdigit:]]+$/ ||
       length($3)!=36 || !decimal($4))fail("malformed or repeated session identity")
    session=$2; session_pid=$4
}
$1=="IDENTITY" {
    if(identified || NF!=6 || !decimal($2) || !decimal($3) || !decimal($4) || !decimal($5) ||
       (session!="" && !eq($4,session_pid)))fail("invalid owner identity")
    identified=1; gen=$3; pid=$4; path=$6
}
$1=="SAMPLE_BEGIN" {
    if(!identified || active || NF!=6 || !eq($2,gen) || !decimal($3) || $3+0!=++seq ||
       !stamp($4) || !eq($5,pid) || $6!=path ||
       (last_start && $4-last_start<1000000000))fail("invalid capture envelope")
    start=$4; previous=$4; last_start=$4; active=1; index_next=0; fingerprint=1; source_open=0
}
$1=="SOURCE_BEGIN" {
    if(!active || source_open || index_next>=4 || NF!=5 || !eq($2,gen) || !eq($3,seq) ||
       $4!=names[index_next] || !stamp($5) || $5<previous)fail("bad source start")
    source_open=1; sub_start=$5
}
$1=="SOURCE" {
    if(!active || NF!=10 || !eq($2,gen) || !eq($3,seq) || !eq($4,index_next) ||
       index_next>=4 || !stamp($5) || !stamp($6) || $5<previous ||
       (source_open && $5<sub_start) || $6<$5)fail("missing, duplicate, foreign or unordered source")
    if(!source_open && $9!="Skipped")fail("missing source begin")
    if($4==0) first=$5
    ok=(($4==0 && $9=="ConfirmedOnline" && $7=="2" && $8=="0" && $10=="310a") ||
        ($4==1 && $9=="Valid" && $7=="0" && $8=="0" && decimal($10) && $10+0<85) ||
        ($4==2 && $9=="Valid" && $7=="0" && $8=="0" && $10~/^[0-9]+:[0-9]+:[0-9]+:[0-9]+$/) ||
        ($4==3 && $9=="Valid" && $7=="0" && $8=="0" && $10~/^[0-9]+:[0-9]+:[0-9]+$/))
    fingerprint=fingerprint && ok && $6-$5<=500000000
    index_next++; rows++; previous=$6; source_open=0
}
$1=="SAMPLE_END" {
    if(!active || source_open || index_next!=4 || NF!=6 || !eq($2,gen) || !eq($3,seq) ||
       !eq($4,start) || !stamp($5) || $5<previous || ($6!="0" && $6!="1") ||
       (($6=="1") != (fingerprint && $5-start<=500000000)))fail("invalid aggregate or incomplete source set")
    valid=($6=="1"); end=$5; active=0
}
$1=="AUTH" {
    if(NF!=7 || ($6!="0" && $6!="1"))fail("invalid authorization record")
    if($6!="1")next
    if(active || !valid || !eq($3,seq) || !stamp($2) || $2<end ||
       !decimal($4) || !decimal($5) || $4+$5>268435456 ||
       $2-first>500000000 || !eq($7,sprintf("%.0f",$2-first)))fail("unauthorized capture or exposure")
    checks++
}
END {
    if(active)fail("truncated capture")
    if(!seq)fail("no per-source captures")
    if(bad) exit 1
    printf "captures=%d sources=%d authorizations=%d identity=%s\n",seq,rows,checks,(session!=""?"explicit":"historical_gen_pid")
}

