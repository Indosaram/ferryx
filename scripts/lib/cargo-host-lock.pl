#!/usr/bin/perl
# One Ferryx build at a time on this host, however it was started (ssh, ferryx-cli exec, a pane,
# scripts/build-remote.sh, a release).
#
# "install" copies this file to ~/.local/bin/ferryx-build-lock and points ~/.cargo/bin/cargo, which
# rustup makes a link to itself, at it. Called as "cargo" it takes the lock for commands that
# compile a Ferryx checkout, then execs rustup as cargo. The exec keeps the pid, so the owner on
# record is the cargo process itself and the lock is free the moment that process is gone; nothing
# has to release it. Other projects and commands that compile nothing go straight through.
#
#   ferryx-build-lock hold <pid>   take the lock for a running shell, so a script that runs several
#                                  cargo commands keeps it between them; its children pass through
#   ferryx-build-lock status       print the owner, or "free"
#   perl cargo-host-lock.pl install
#   ln -sf rustup ~/.cargo/bin/cargo && rm ~/.local/bin/ferryx-build-lock      uninstalls it
#
# FERRYX_BUILD_LOCK_WAIT: seconds to wait for another build (default 7200), then exit 75.
# Not covered: a toolchain's own cargo called by path or through "rustup run".
use strict;
use warnings;
use Cwd qw(abs_path getcwd);
use Fcntl qw(:flock);
use File::Basename qw(basename dirname);
use File::Copy qw(copy);
use File::Path qw(make_path);

my $home = $ENV{HOME} or fail("HOME is not set");
my $dir = "$home/.cache/ferryx-build-lock";
my $installed = "$home/.local/bin/ferryx-build-lock";
# Commands that compile nothing. Anything not listed takes the lock.
my %free = map { $_ => 1 } qw(
  add clean config fetch fmt generate-lockfile help info init locate-project login logout metadata
  new owner pkgid read-manifest remove report rm search sort tree uninstall update vendor
  verify-project version yank);

sub fail { print STDERR "ferryx-build-lock: $_[0]\n"; exit 75 }

# "<pid> <start time>": the start time tells a reused pid from the owner that left the record.
sub identity {
  my ($pid) = @_;
  local @ENV{qw(LC_ALL TZ)} = ("C", "UTC");
  my $start = qx(ps -o lstart= -p $pid 2>/dev/null);
  $start =~ s/^\s+|\s+$//g;
  return $start eq "" ? undef : "$pid $start";
}

sub live_owner {
  open(my $in, "<", "$dir/owner") or return;
  my $record = <$in> // "";
  chomp $record;
  my ($pid) = $record =~ /^(\d+) / or return;
  return (identity($pid) // "") eq $record ? $pid : undef;
}

sub is_ancestor {
  my ($pid) = @_;
  my %parent = map { /^\s*(\d+)\s+(\d+)/ ? ($1 => $2) : () } qx(ps -A -o pid= -o ppid=);
  for (my $at = $$; $at && $at > 1; $at = $parent{$at}) { return 1 if $at == $pid }
  return 0;
}

# Takes the lock for $pid. The flock covers only the look-and-write, never the build.
sub acquire {
  my ($pid) = @_;
  my $me = identity($pid) or fail("no process $pid");
  my $cap = $ENV{FERRYX_BUILD_LOCK_WAIT} // 7200;
  $cap =~ /^\d+$/ or fail("FERRYX_BUILD_LOCK_WAIT must be a number of seconds, got '$cap'");
  make_path($dir);
  my ($start, $logged) = (time, -1);
  while (1) {
    open(my $guard, ">>", "$dir/guard") or fail("cannot open $dir/guard: $!");
    flock($guard, LOCK_EX) or fail("cannot lock $dir/guard: $!");
    my $owner = live_owner();
    return if defined $owner && ($owner == $pid || is_ancestor($owner));
    if (!defined $owner) {
      open(my $out, ">", "$dir/owner.new") or fail("cannot write $dir/owner.new: $!");
      print $out "$me\n";
      close($out) && rename("$dir/owner.new", "$dir/owner") or fail("cannot record the owner: $!");
      return;
    }
    close($guard);
    my $waited = time - $start;
    my $what = qx(ps -o command= -p $owner 2>/dev/null);
    chomp $what;
    $what = substr($what, 0, 160);
    fail("another Ferryx build still holds this host after $waited s (pid $owner: $what)") if $waited >= $cap;
    if (int($waited / 300) != $logged) {
      $logged = int($waited / 300);
      print STDERR "ferryx-build-lock: waiting for another Ferryx build ($waited s of $cap s, pid $owner: $what)\n";
    }
    sleep 2;
  }
}

# Whether this cargo command line compiles a Ferryx checkout.
sub needs_lock {
  my @args = @_;
  my ($from, $sub, $next) = (getcwd());
  while (@args) {
    my $arg = shift @args;
    last if $arg eq "--";
    return 0 if !defined $sub && $arg =~ /^(?:-V|--version|--list)$/ || $arg =~ /^(?:-h|--help)$/;
    if ($arg eq "-C" || $arg eq "--manifest-path") {
      my $path = shift(@args) // return 0;
      $from = $arg eq "-C" ? $path : dirname($path);
    } elsif ($arg =~ /^--manifest-path=(.+)/) { $from = dirname($1) }
    elsif (!defined $sub && $arg =~ /^(?:--config|--color|-Z)$/) { shift @args }
    elsif ($arg !~ /^[-+]/) {
      if (!defined $sub) { $sub = $arg } elsif (!defined $next) { $next = $arg }
    }
  }
  return 0 if !defined $sub || $free{$sub};
  return 0 if $sub eq "tauri" && ($next // "") !~ /^(?:build|dev|bundle|android|ios)$/;
  for (my $at = abs_path($from); defined $at; $at = dirname($at)) {
    return 1 if -d "$at/src-tauri" && glob("\Q$at\E/crates/ferryx-*");
    last if $at eq dirname($at);
  }
  return 0;
}

sub install {
  my $bin = "$home/.cargo/bin";
  my ($cargo, $rustup) = ("$bin/cargo", "$bin/rustup");
  -x $rustup or fail("$rustup is missing");
  my $now = abs_path($cargo) // "";
  my $same = -e $cargo && (stat $cargo)[1] == (stat $rustup)[1];
  $same || $now eq (abs_path($installed) // "") || !-e $cargo
    or fail("$cargo is not rustup's; leaving it alone");
  make_path(dirname($installed));
  copy($0, "$installed.new") && chmod(0755, "$installed.new") && rename("$installed.new", $installed)
    or fail("cannot write $installed: $!");
  unlink "$cargo.new";
  symlink($installed, "$cargo.new") && rename("$cargo.new", $cargo) or fail("cannot link $cargo: $!");
  print "ferryx-build-lock: installed\n";
}

if (basename($0) eq "cargo") {
  my $rustup = dirname($0) . "/rustup";
  acquire($$) if needs_lock(@ARGV);
  exec { $rustup } "cargo", @ARGV or fail("cannot run $rustup: $!");
}
my $mode = shift(@ARGV) // "";
if ($mode eq "install") { install() }
elsif ($mode eq "hold" && ($ARGV[0] // "") =~ /^\d+$/) { acquire($ARGV[0]) }
elsif ($mode eq "status") {
  my $owner = live_owner();
  print defined $owner ? "$owner " . qx(ps -o command= -p $owner) : "free\n";
} else { print STDERR "usage: ferryx-build-lock hold <pid> | status | install\n"; exit 2 }
