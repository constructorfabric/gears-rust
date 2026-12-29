#!/usr/bin/env perl
#
# Scans added lines for forbidden words/phrases. Rules: .github/forbidden-words.json.
#
# Usage:
#   check-forbidden-words.pl <base_sha> <head_sha>   lines added between merge-base(base, head) and head (CI, pre-push)
#   check-forbidden-words.pl --staged                lines added by the staged changes (pre-commit)
#
# Only stock perl modules are used (JSON::PP, Encode), so this runs as is on macOS, Linux and
# Git Bash on Windows: no jq, no bash >= 4, no GNU grep -P.
# Exit status: 0 clean, 1 forbidden phrases found, 2 usage or git error.
use strict;
use warnings;
use utf8;
binmode STDOUT, ':encoding(UTF-8)';
use Encode qw(decode);
use JSON::PP;

my $CONFIG_FILE = '.github/forbidden-words.json';

sub die2 { print "::error::$_[0]\n"; exit 2; }

# git(@args): stdout of a git command as raw bytes; exits 2 if git fails.
sub git {
    open(my $fh, '-|', 'git', @_) or die2("cannot run git: $!");
    binmode $fh;
    local $/;
    my $out = <$fh> // '';
    close $fh or die2("git @_ failed");
    return $out;
}

my $staged = @ARGV == 1 && $ARGV[0] eq '--staged';
my @range;
if ($staged) {
    @range = ('--cached');
} elsif (@ARGV == 2) {
    chomp(my $mb = git('merge-base', @ARGV));
    @range = ($mb, $ARGV[1]);
} else {
    print STDERR "usage: $0 <base_sha> <head_sha> | --staged\n";
    exit 2;
}

if (!-f $CONFIG_FILE) {
    print "::notice::No forbidden-words.json; skipping check\n";
    exit 0;
}
my $config = eval {
    open(my $fh, '<:raw', $CONFIG_FILE) or die "$!\n";
    local $/;
    JSON::PP->new->decode(scalar <$fh>);
} or die2("cannot read $CONFIG_FILE: $@");

# glob_re(glob): the glob as an anchored regex, with the semantics of bash `[[ path == glob ]]`
# that the original script used: `*` also matches `/`, `?` is one character, `[...]` a class.
sub glob_re {
    my ($glob) = @_;
    my $re = '';
    while (length $glob) {
        if ($glob =~ s/^\*+//)                { $re .= '.*'; }
        elsif ($glob =~ s/^\?//)              { $re .= '.'; }
        elsif ($glob =~ s/^\[(!|\^)?([^\]]+)\]//) {
            my ($neg, $set) = ($1, $2);
            $set =~ s/\\/\\\\/g;
            $re .= '[' . ($neg ? '^' : '') . $set . ']';
        }
        elsif ($glob =~ s/^\\(.)//s)          { $re .= quotemeta $1; }
        else { $glob =~ s/^(.)//s; $re .= quotemeta $1; }
    }
    return qr/\A$re\z/s;
}
sub globs { [map { glob_re($_) } grep { length } @{ $_[0] // [] }] }
sub excluded { my ($path, $res) = @_; for (@$res) { return 1 if $path =~ $_ } return 0 }

my $global_ex = globs($config->{excludePaths});
my @rules;
for my $r (@{ $config->{rules} // [] }) {
    my $ci = !($r->{caseSensitive} // JSON::PP::false);
    my $re = eval { $ci ? qr/$r->{pattern}/i : qr/$r->{pattern}/ }
        or die2("bad pattern $r->{pattern}: $@");
    push @rules, { re => $re, message => $r->{message} // '', ex => globs($r->{excludePaths}) };
}
if (!@rules) { print "No rules defined; nothing to check.\n"; exit 0; }

# unquote(path): undo git's C-style quoting of unusual paths ("a\tb", "\303\251").
sub unquote {
    my ($p) = @_;
    return $p unless $p =~ s/^"(.*)"$/$1/s;
    my %esc = (n => "\n", t => "\t", r => "\r", a => "\a", b => "\b", f => "\f", v => "\013");
    $p =~ s{\\([0-7]{3}|.)}{length $1 == 3 ? chr(oct $1) : ($esc{$1} // $1)}ge;
    return $p;
}

# A path or line goes into output parsed line by line: a GitHub Actions workflow command (::error, whose
# property values must not hold "%", CR, LF, ":" or ","; its message not "%", CR or LF) or the terminal.
# git quotes a path with control characters and unquote() decodes them, so neutralize them on output.
sub gha_prop { my ($s) = @_; $s =~ s/([%\r\n:,])/sprintf('%%%02X', ord $1)/ge; return $s; }
sub gha_data { my ($s) = @_; $s =~ s/([%\r\n])/sprintf('%%%02X', ord $1)/ge; return $s; }
sub tty { my ($s) = @_; $s =~ s/([\x00-\x08\x0a-\x1f\x7f])/sprintf('\\x%02x', ord $1)/ge; return $s; }

# --inter-hunk-context=0: a diff.interHunkContext setting would merge hunks over context lines, which the
# parser below does not count.
my $diff = git('-c', 'core.quotePath=false', 'diff', '--no-color', '--no-ext-diff', '--no-prefix',
               '--unified=0', '--inter-hunk-context=0', '--diff-filter=ACMR', @range);

my ($file, $skip, $line, $old_left, $new_left) = ('', 1, 0, 0, 0);
my $violations = 0;
for (split /\n/, $diff) {
    # Inside a hunk, count lines from its header: an added "++ x" also reads as "+++ x".
    if ($old_left || $new_left) {
        if (s/^-//) { $old_left--; next; }
        next unless s/^\+//;
        $new_left--;
    } else {
        if (/^\+\+\+ (.*)$/) {
            my $p = $1;
            # git ends the name with a TAB when it contains a space
            $p =~ s{\t\z}{};
            $file = decode('UTF-8', unquote($p));
            $skip = excluded($file, $global_ex);
        } elsif (/^@@ -\d+(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/) {
            ($old_left, $line, $new_left) = ($1 // 1, $2, $3 // 1);
        }
        next;
    }
    my $n = $line++;
    next if $skip;
    my $text = decode('UTF-8', $_);
    for my $r (@rules) {
        next if $text !~ $r->{re} || excluded($file, $r->{ex});
        if ($staged) {
            print tty($file) . ":${n}: Forbidden phrase: " . tty($r->{message}) . "\n    " . tty($text =~ s/\r\z//r) . "\n";
        } else {
            print '::error file=' . gha_prop($file) . ",line=${n}::Forbidden phrase: " . gha_data($r->{message}) . "\n";
        }
        $violations++;
    }
}

print "\n";
if ($violations) {
    print "❌ Found $violations forbidden phrase occurrence(s) in added lines.\n";
    print "   Update the wording or adjust .github/forbidden-words.json if a rule is wrong.\n";
    exit 1;
}
print "✅ No forbidden phrases found in added lines.\n";
exit 0;
