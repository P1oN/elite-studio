use strict;
use warnings;
use Digest::SHA qw(sha256_hex);
use Fcntl qw(O_RDONLY O_NONBLOCK O_NOFOLLOW O_WRONLY O_CREAT O_EXCL LOCK_EX LOCK_NB);
use File::Temp;

my ($path, $digest, $operation, @payload) = @ARGV;
die "Invalid Elite Studio helper request\n" unless
    defined($operation) && $path =~ m{\A/} && $digest =~ /\A[0-9a-f]{64}\z/ &&
    (($operation eq 'read' && !@payload) ||
     ($operation eq 'usb-input' && @payload == 1 &&
      $payload[0] =~ m{\A/private/tmp/elite-usb-[a-zA-Z0-9]{12}/reports\.sock\z}) ||
     (($operation eq 'apply' || $operation eq 'firmware') && @payload == 1 &&
      length($payload[0]) > 0 && length($payload[0]) <= 6000));

# App bundle directories may be user-writable even after authorization.
# Verify the bytes we actually opened and execute only a private copy.
sysopen(my $source, $path, O_RDONLY | O_NONBLOCK | O_NOFOLLOW)
    or die "Cannot open Elite Studio USB helper\n";
my @metadata = stat($source);
my $limit = 16 * 1024 * 1024;
die "Invalid Elite Studio USB helper file\n" unless
    @metadata && -f _ && $metadata[7] > 0 && $metadata[7] <= $limit;
binmode($source) or die "Cannot read Elite Studio USB helper\n";
my $bytes = '';
while (1) {
    my $length = sysread($source, my $chunk, 64 * 1024);
    die "Cannot read Elite Studio USB helper\n" unless defined($length);
    last unless $length;
    $bytes .= $chunk;
    die "Invalid Elite Studio USB helper size\n" if length($bytes) > $limit;
}
close($source) or die "Cannot close Elite Studio USB helper source\n";
die "Elite Studio USB helper checksum mismatch\n" unless sha256_hex($bytes) eq $digest;

umask(0077);
# Keep other copies of the app out of the USB protocol while firmware restarts.
my $lock;
if ($> == 0) {
    sysopen($lock, '/private/var/run/com.elite-studio.usb.lock',
        O_WRONLY | O_CREAT | O_NONBLOCK | O_NOFOLLOW, 0600)
        or die "Cannot open the Elite Studio USB lock\n";
    flock($lock, LOCK_EX | LOCK_NB)
        or die "Another Elite Studio USB operation is running\n";
}
my $stage = File::Temp->newdir('elite-studio.XXXXXXXX', DIR => '/private/var/tmp', CLEANUP => 1);
my $executable = "$stage/elite-studio-profile";
sysopen(my $copy, $executable, O_WRONLY | O_CREAT | O_EXCL, 0700)
    or die "Cannot stage Elite Studio USB helper\n";
binmode($copy) or die "Cannot write Elite Studio USB helper copy\n";
print {$copy} $bytes or die "Cannot write Elite Studio USB helper copy\n";
close($copy) or die "Cannot finish Elite Studio USB helper copy\n";

my $status = system { $executable } $executable, $operation, @payload;
die "Elite Studio USB helper did not exit normally\n" if $status == -1 || ($status & 127);
exit($status >> 8);
