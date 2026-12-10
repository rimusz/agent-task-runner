#!/bin/sh
# Public hygiene check: this repo is public, so no tracked file may hold
# internal data such as a real tailnet name, a Tailscale address, a real home
# folder, a chat id, an internal rule id, a token or a personal mail address.
#
# Patterns: tests/public-hygiene.patterns (generic regexes, public). Names of
# people, hosts, private repos and products never go in the repo: put them,
# one case-insensitive regex per line, in the untracked file
# .public-hygiene.local (or the file in PUBLIC_HYGIENE_LOCAL) and this script
# checks them too. A hit prints the file, the line and the rule, never the
# matched text, so the CI log does not repeat it.
#
#   sh tests/public-hygiene.sh           # every tracked file
#   sh tests/public-hygiene.sh --stdin   # text on stdin (commit message, PR body)
set -eu
cd "$(dirname "$0")/.."

patterns=tests/public-hygiene.patterns
local_file=${PUBLIC_HYGIENE_LOCAL:-.public-hygiene.local}
[ -f "$local_file" ] || local_file=

scan='
use strict; use warnings;
my ($patterns, $local, $mode) = @ARGV[0..2];
my @rules;
sub load {
    my ($file, $ci, $label) = @_;
    open(my $fh, "<", $file) or die "public-hygiene: cannot read $file\n";
    my $why = "";
    while (my $l = <$fh>) {
        chomp $l; $l =~ s/\r$//;
        if ($l =~ /^\s*#\s*(.*)$/) { $why = $1; next; }
        next if $l =~ /^\s*$/;
        my $rx = eval { $ci ? qr/$l/i : qr/$l/ };
        die "public-hygiene: bad regex in $file line $.\n" unless $rx;
        push @rules, [$rx, $label // ($why || "rule at $file line $.")];
        $why = "";
    }
}
load($patterns, 0, undef);
load($local, 1, "a name from the local deny-list") if $local ne "";
my $hits = 0;
sub check {
    my ($name, $fh) = @_;
    while (my $l = <$fh>) {
        for my $r (@rules) {
            if ($l =~ $r->[0]) { print "$name:$.: $r->[1]\n"; $hits++; }
        }
    }
}
if ($mode eq "--stdin") {
    check("stdin", *STDIN);
} else {
    local $/ = "\0";
    my @files = <STDIN>;
    chomp @files;
    local $/ = "\n";
    for my $f (@files) {
        next if $f eq $patterns || !-f $f || -l $f || -B $f;
        open(my $fh, "<", $f) or next;
        check($f, $fh);
        close $fh;
    }
}
if ($hits) {
    print STDERR "public-hygiene: $hits hit(s). This repo is public: use neutral examples (host-a, example/app-repo, <chat-id>, /home/user).\n";
    exit 1;
}
'

if [ "${1:-}" = "--stdin" ]; then
    perl -e "$scan" "$patterns" "$local_file" --stdin
else
    git ls-files -z | perl -e "$scan" "$patterns" "$local_file" files
fi
