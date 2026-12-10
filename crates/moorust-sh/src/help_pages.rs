//! Short manual pages for `help COMMAND` and `man COMMAND`, kept in the binary because the
//! image has no /usr/share/man. One entry per command: the names it answers to, then the
//! text (usage line first, then options and examples). Keep them short: a screen at most.

pub const PAGES: &[(&str, &str)] = &[
    // ───────────── files ─────────────
    ("ls", "ls [-laAh1RtSrdFn] [FILE...]
List directory contents.
  -l  long listing (mode, owner, size, time)   -a  include hidden files   -A  no . and ..
  -h  sizes like 4.0K 12M     -1  one per line   -R  recursive   -d  directories themselves
  -t  newest first   -S  biggest first   -r  reverse order   -F  mark dirs/ links@ programs*
  -n  numeric user and group
Examples:
  ls -lh /var/log
  ls -ltr ~        (newest at the bottom)"),
    ("cp", "cp [-rRafpv] SOURCE... DEST
Copy files; -r (or -R, -a) copies directories with their contents.
  -f  overwrite   -p  keep mode and times   -v  name each file
Examples:
  cp /etc/motd /tmp/
  cp -a /root/site /data/backup-site"),
    ("mv", "mv [-fv] SOURCE... DEST
Move or rename files and directories (copies when DEST is on another disk).
Example:
  mv notes.txt notes-old.txt"),
    ("rm", "rm [-rRfvd] FILE...
Remove files. -r removes directories with everything in them, -f ignores missing files,
-d removes empty directories. There is no undo.
Example:
  rm -rf /tmp/build"),
    ("mkdir", "mkdir [-pv] [-m MODE] DIR...
Create directories. -p creates the parents too and is quiet if it exists.
Example:
  mkdir -p /data/www/html"),
    ("rmdir", "rmdir DIR...
Remove empty directories."),
    ("ln", "ln [-sfnv] TARGET LINK
Make a link. -s symbolic link (the usual one), -f replace LINK if it exists.
Example:
  ln -s /data/www /root/www"),
    ("touch", "touch FILE...
Create empty files, or set the time of existing ones to now."),
    ("chmod", "chmod [-R] MODE FILE...
Change permissions. MODE is octal (755, 600) or symbolic (u+x, go-w, a=r).
Examples:
  chmod 600 ~/.ssh/authorized_keys
  chmod -R u+rwX /data/share"),
    ("chown", "chown [-R] USER[:GROUP] FILE...
Change the owner (names from /etc/passwd or numbers).
Example:
  chown -R ana:ana /data/home/ana"),
    ("stat", "stat FILE...
Show size, mode, owner, inode and times of files."),
    ("find", "find [DIR...] [TEST...] [ACTION]
Search a directory tree. Tests: -name PAT, -iname PAT, -type f|d|l, -size [+-]N[ckMG],
-mtime [+-]DAYS, -empty, -maxdepth N, -mindepth N, ! or -not.
Actions: -print (default), -print0, -delete, -exec CMD {} ;
Examples:
  find / -name '*.conf'
  find /var/log -type f -size +1M
  find /tmp -mtime +7 -delete"),
    ("du", "du [-shak] [-d DEPTH] [FILE...]
Disk usage of directories. -s total only, -h human sizes, -a files too, -d depth.
Example:
  du -sh /data/*"),
    ("df", "df [-hkaT] [PATH...]
Free space on mounted filesystems. -h human sizes, -T show the type, -a all mounts.
Example:
  df -h"),
    ("basename", "basename PATH [SUFFIX]
The last part of a path, without SUFFIX.  basename /a/b.txt .txt  ->  b"),
    ("dirname", "dirname PATH
The directory part of a path.  dirname /a/b.txt  ->  /a"),
    ("readlink realpath", "readlink [-fn] PATH   |   realpath PATH
Where a symbolic link points; -f (and realpath) gives the full resolved path."),
    ("pwd", "pwd
Print the current directory."),
    ("mktemp", "mktemp [-d] [-p DIR] [TEMPLATE]
Create a new empty temporary file (or directory with -d) and print its name.
TEMPLATE ends in XXXXXX, which is replaced by random characters.
Example:
  f=$(mktemp); echo hello > $f"),
    ("file", "file FILE...
Guess what kind of data a file holds (text, ELF program, gzip, image, ...).
Example:
  file /bin/sh /etc/motd"),
    ("cmp", "cmp [-s] FILE1 FILE2
Compare two files byte by byte; prints the first difference. -s: say nothing, only the
exit status (0 same, 1 different)."),
    // ───────────── text ─────────────
    ("cat", "cat [-nbAEs] [FILE...]
Print files (or standard input). -n number lines, -b number non-empty lines, -s squeeze
empty lines, -E mark line ends with $, -A show control characters."),
    ("echo", "echo [-neE] [TEXT...]
Print text. -n no newline at the end, -e understand \\n \\t \\033 escapes."),
    ("printf", "printf FORMAT [ARG...]
Formatted output: %s %d %x %o %f %c %%, widths like %-10s %05d, escapes \\n \\t.
Example:
  printf '%-10s %5d\\n' disk 42"),
    ("grep", "grep [-ivncloqrREFhHwxs] [-e PATTERN] [-m N] [-A N] [-B N] [-C N] PATTERN [FILE...]
Print lines matching a regular expression.
  -i  ignore case   -v  lines NOT matching   -n  line numbers   -c  count
  -l  file names only   -r  search directories   -E  extended regex   -F  fixed string
  -w  whole words   -x  whole lines   -o  only the match   -q  quiet (exit status only)
  -A/-B/-C N  lines of context after/before/around
Examples:
  grep -rn 'Listen' /etc
  dmesg | grep -i usb"),
    ("sed", "sed [-nirE] [-e SCRIPT] [SCRIPT] [FILE...]
Stream editor: s/OLD/NEW/[g], d, p, addresses N, $, /re/, ranges. -i edits files in place,
-n prints only what p says, -E extended regex.
Examples:
  sed -i 's/8080/80/g' /etc/app.conf
  sed -n '10,20p' log.txt"),
    ("awk", "awk [-F SEP] [-v VAR=VALUE] 'PROGRAM' [FILE...]
Pattern-action language for columns of text: $1 $2 ... $NF, NR, NF, BEGIN/END blocks,
if/while/for, printf, arrays, length/substr/index/split/sub/gsub/tolower/toupper.
Examples:
  ps | awk '{print $1, $NF}'
  awk -F: '$3 >= 1000 {print $1}' /etc/passwd
  df | awk 'NR>1 {sum += $3} END {print sum}'"),
    ("head", "head [-n N] [-c N] [FILE...]
The first 10 (or N) lines; -c bytes instead of lines. head -5 is head -n 5."),
    ("tail", "tail [-f] [-n N] [-c N] [FILE...]
The last 10 (or N) lines. -f keeps following the file as it grows (Ctrl+C to stop).
Example:
  tail -f /var/log/sshd.log"),
    ("wc", "wc [-lwcmL] [FILE...]
Count lines, words and bytes. -l lines only, -w words, -c bytes, -m characters,
-L longest line."),
    ("sort", "sort [-rnuf] [-k N] [-t SEP] [-o FILE] [FILE...]
Sort lines. -n numeric, -r reverse, -u drop duplicates, -f ignore case, -k by field N,
-t field separator.
Example:
  du -s * | sort -n"),
    ("uniq", "uniq [-cdui] [FILE]
Drop repeated adjacent lines (sort first). -c count, -d only repeated, -u only unique,
-i ignore case.
Example:
  cut -d' ' -f1 access.log | sort | uniq -c | sort -rn"),
    ("cut", "cut -d SEP -f LIST | -c LIST | -b LIST [-s] [FILE...]
Pick fields or characters, e.g. -f1,3 or -f2- or -c1-10.
Example:
  cut -d: -f1 /etc/passwd"),
    ("tr", "tr [-dscC] SET1 [SET2]
Translate or delete characters: tr a-z A-Z, tr -d '\\r', tr -s ' '."),
    ("tee", "tee [-ai] FILE...
Copy standard input to the files and to the screen. -a appends."),
    ("seq", "seq [FIRST [STEP]] LAST
Print a sequence of numbers.  seq 5  |  seq 0 2 10"),
    ("yes", "yes [TEXT]
Print TEXT (or y) forever; for answering questions: yes | command."),
    ("diff", "diff [-u] [-U N] [-q] OLD NEW
Show the differences between two files (unified format). -q only says if they differ.
Example:
  diff -u app.conf.orig app.conf > fix.patch"),
    ("patch", "patch [-R] [-p N] [-i FILE] [-u] [FILE]
Apply a unified diff (from standard input or -i). -p N strips N leading path parts,
-R undoes it.
Example:
  patch -p1 < fix.patch"),
    ("comm", "comm [-123] FILE1 FILE2
Compare two sorted files: column 1 only in FILE1, 2 only in FILE2, 3 in both.
-1 -2 -3 hide that column.  comm -12 a b  prints the lines in both."),
    ("cksum sha256sum", "cksum [FILE...]   |   sha256sum [FILE...]
Checksums: cksum is the POSIX CRC and size, sha256sum the SHA-256 hash.
Example:
  sha256sum moorust.iso"),
    ("test [", "test EXPRESSION   |   [ EXPRESSION ]
Check a condition (exit status 0 = true). -f FILE, -d DIR, -e PATH, -s non-empty,
-r/-w/-x, -z STR, -n STR, A = B, A != B, N -eq/-ne/-lt/-le/-gt/-ge M, ! -a -o.
Example:
  [ -f /etc/network.conf ] && echo configured"),
    ("expr", "expr EXPRESSION
Evaluate arithmetic and string expressions: + - * / % = != < > & | : (regex match),
length STR, substr STR POS LEN, index STR CHARS. Quote * and parentheses.
Example:
  expr 7 \\* 6"),
    ("bc", "bc [-l]
Calculator language read from standard input: + - * / % ^, variables, scale=N for
decimals, if/while/for. -l loads the math library (s c a l e j) and scale=20.
Example:
  echo 'scale=2; 10/3' | bc"),
    ("true false", "true   |   false
Do nothing, successfully (exit status 0) or not (1)."),
    ("sleep", "sleep N[s|m|h|d]
Wait N seconds (decimals allowed: sleep 0.5)."),
    ("timeout", "timeout [-s SIGNAL] [-k KILLAFTER] DURATION COMMAND [ARG...]
Run a command and stop it if it is still running after DURATION (5, 10s, 2m).
Exit status 124 if it timed out.
Example:
  timeout 10 ping 10.0.0.1"),
    ("nohup", "nohup COMMAND [ARG...] [&]
Run a command that keeps going after you log out; output goes to nohup.out.
Example:
  nohup ./backup.sh &"),
    ("xargs", "xargs [-0] [-r] [-n N] [-I STR] [COMMAND [ARG...]]
Build command lines from standard input. -0 NUL-separated input, -r nothing if empty,
-n N at most N per command, -I {} put each item where {} is.
Example:
  find /tmp -name '*.log' | xargs rm"),
    ("env", "env [-i] [NAME=VALUE...] [COMMAND...]
Print the environment, or run a command with changes to it."),
    ("which", "which NAME...
Where a command lives in $PATH."),
    ("watch", "watch [-n SECONDS] COMMAND
Run a command again and again (every 2 s), showing its output full screen. Ctrl+C stops.
Example:
  watch -n 1 'cat /proc/loadavg'"),
    // ───────────── archives ─────────────
    ("tar", "tar -c|-x|-t [-z] [-v] [-f ARCHIVE] [-C DIR] [FILE...]
Archives. -c create, -x extract, -t list, -z gzip, -v name each file, -f the archive
file (- for standard input/output), -C change to DIR first. tar xzf also works.
Examples:
  tar czf site.tar.gz /data/www
  tar xzf site.tar.gz -C /tmp"),
    ("gzip gunzip zcat", "gzip [-dcfk1-9] [FILE...]   |   gunzip FILE.gz   |   zcat FILE.gz
Compress (FILE -> FILE.gz) or decompress. -d decompress, -c to standard output,
-k keep the original, -1 fast ... -9 small."),
    ("xz unxz", "xz [-dkc] [-0..-9] FILE...   |   unxz FILE.xz
Compress to .xz (small, slower) or decompress with -d / unxz. -k keep, -c to stdout."),
    ("bzip2 bunzip2", "bzip2 [-dkc] FILE...   |   bunzip2 FILE.bz2
Compress to .bz2 or decompress. -k keep the original, -c to standard output."),
    ("zip", "zip [-r] [-q] ARCHIVE.zip FILE...
Make a .zip archive (readable on Windows and phones). -r include directories.
Example:
  zip -r photos.zip /data/home/ana/Pictures"),
    ("unzip", "unzip [-l] [-o] [-d DIR] ARCHIVE.zip
Extract a .zip. -l list only, -d into DIR, -o overwrite without asking."),
    ("xzcat bzcat", "xzcat FILE.xz...    bzcat FILE.bz2...
Print a compressed file without unpacking it to disk.
Example:
  xzcat log.txt.xz | grep error"),
    ("zstd unzstd zstdcat", "zstd [-d] [-c] [-k] [-f] [--rm] FILE...   unzstd FILE.zst   zstdcat FILE.zst
Zstandard. Unpacking is complete; compressing uses the fastest (weakest) level only.
The input file is kept unless --rm is given.
Example:
  tar -xf backup.tar.zst"),
    ("locale", "locale
Show the language settings. MooRust always uses UTF-8 (LANG=C.UTF-8)."),
    // ───────────── editors and viewers ─────────────
    ("nano edit", "nano [FILE]   (also: edit)
Simple full-screen editor. ^O save, ^X leave, ^W search, ^K cut line, ^U paste,
^G or F1 help, Alt+X hide the help bar."),
    ("vi vim", "vi [FILE]
Modal editor. i insert, Esc back to command mode, :w save, :q quit, :wq both, :q! quit
without saving, dd delete line, yy/p copy/paste line, /text search, u undo."),
    ("less more", "less FILE   |   COMMAND | less
Page through text. Space/PgDn forward, b back, /text search, n next match, g/G start/end,
h help, q quit."),
    ("mc", "mc [DIR]
Two-panel file manager: Tab switches panel, F5 copy, F6 move, F7 mkdir, F8 delete,
F3 view, F4 edit, F10 quit. Ctrl+O shows the shell. Can open sftp:// panels."),
    ("fbview", "fbview FILE.png|jpg|gif|bmp
Show a picture on the console's screen (framebuffer). q leaves."),
    ("top htop", "top   (also: htop)
Live list of processes with CPU and memory use. q quits, h help, k kill, sorting keys
shown on screen."),
    ("clear", "clear
Clear the screen."),
    // ───────────── system ─────────────
    ("ps", "ps [aux | -ef]
List processes. 'ps aux' adds user, memory and state columns."),
    ("kill", "kill [-SIGNAL] PID...   |   kill -l
Send a signal (TERM by default; -9 or -KILL forces). kill -l lists the signals."),
    ("killall", "killall [-SIGNAL] NAME...
Signal every process with that name."),
    ("pgrep pkill", "pgrep [-l] [-f] [-u USER] PATTERN   |   pkill [-SIGNAL] [-f] [-u USER] PATTERN
Find processes by name (pgrep prints PIDs) or signal them (pkill). -f matches the whole
command line, -l prints names too.
Example:
  pkill -f 'python3 server.py'"),
    ("free", "free [-h|-k|-m|-g]
Memory and swap use."),
    ("uptime", "uptime
Time, how long the machine has been running, and the load average."),
    ("uname", "uname [-asnrvmo]
System name; -a everything, -r kernel version, -m machine type."),
    ("date", "date [-u] [+FORMAT]   |   date -s 'YYYY-MM-DD HH:MM[:SS]'
Show or set the time. FORMAT uses %Y %m %d %H %M %S %Z ... -u shows UTC.
Examples:
  date +%Y-%m-%d
  date -s '2026-12-10 14:30'   (then hwclock -w to keep it in the hardware clock)"),
    ("timezone", "timezone [ZONE | list]
Show or set the time zone, e.g. timezone Asia/Jakarta (WIB), Asia/Makassar, Asia/Jayapura,
UTC, or a POSIX rule like WIB-7. 'timezone list' shows the known names."),
    ("hwclock", "hwclock [-r | -s | -w] [--utc | --localtime] [-f /dev/rtcN]
The battery-backed hardware clock (RTC).
  -r  show it (default)   -s  set the system time from it   -w  write the system time to it
  --utc        the RTC keeps UTC (default; /etc/adjtime's third line LOCAL changes it)
  --localtime  the RTC keeps local time (machines that also boot Windows)
Examples:
  hwclock
  ntpdate && hwclock -w"),
    ("dmesg", "dmesg [-n N]
Kernel messages (driver and hardware events). -n N: only the last N.
Example:
  dmesg | grep -i firmware"),
    ("mount", "mount [-r] [-t TYPE] [-o OPTIONS] DEVICE DIR   |   mount
Attach a filesystem; with no arguments list what is mounted.
Example:
  mkdir -p /mnt/usb && mount /dev/sdb1 /mnt/usb"),
    ("umount", "umount [-l] [-f] DIR|DEVICE
Detach a filesystem (-l lazily once no longer busy). Always umount a stick before
pulling it."),
    ("sync", "sync
Write cached data to the disks now."),
    ("reboot poweroff halt", "reboot   |   poweroff   |   halt
Restart or switch off the machine cleanly (services are stopped, disks synced)."),
    ("lsmod insmod rmmod modprobe", "lsmod | modprobe [-q] NAME... | insmod FILE.ko [PARAM=V] | rmmod NAME
Kernel modules (drivers). modprobe loads one with what it needs, by name or device alias;
drivers for the hardware present are loaded automatically.
Example:
  modprobe usb-storage"),
    ("lsblk", "lsblk [-f] [-a] [-b] [-d] [-l] [-n] [-p] [-o COLUMNS] [DEVICE...]
Disks and partitions as a tree: NAME MAJ:MIN RM SIZE RO TYPE MOUNTPOINTS.
  -f  filesystems: NAME FSTYPE LABEL UUID MOUNTPOINTS (needs root to read the disks)
  -o  columns: NAME,KNAME,PATH,MAJ:MIN,RM,SIZE,RO,TYPE,MOUNTPOINT(S),FSTYPE,LABEL,UUID,
      PARTUUID,MODEL   (-o +UUID adds to the usual ones)
  -b  sizes in bytes   -d  no partitions   -l  list, not tree   -n  no header
  -p  full /dev paths   -a  also empty devices
Examples:
  lsblk
  lsblk -o NAME,SIZE,MODEL"),
    ("blkid", "blkid [-s TAG] [-o value|export|device] [DEVICE...]   |   blkid -L LABEL | -U UUID
What is on each disk or partition: TYPE (ext4, vfat, exfat, ntfs, iso9660, swap,
squashfs, btrfs, xfs), LABEL, UUID, and PARTUUID/PARTLABEL from the partition table.
Without DEVICE, all of them (run as root).
Examples:
  blkid
  blkid -s UUID -o value /dev/sda1
  blkid -L MOOPERSIST"),
    ("lsusb", "lsusb [-t] [-v] [-d VENDOR:[PRODUCT]] [-s [BUS:]DEVICE]
USB devices: Bus, Device, ID vendor:product and the names they report.
  -t  as a tree of hubs and ports, with each interface's class and driver
  -v  also the interfaces    -d / -s  only matching devices
Example:
  lsusb -t"),
    ("lspci", "lspci [-n | -nn] [-k] [-v] [-D] [-s SLOT] [-d VENDOR:[DEVICE]]
PCI devices: slot, class and vendor. -nn adds the [vendor:device] numbers (search these
on the web for the exact model), -n numbers only, -k the driver in use and the kernel
modules that fit, -D with the domain.
Example:
  lspci -nnk"),
    ("neofetch", "neofetch
A summary of this machine: system, kernel, CPU, GPU, memory, disk, addresses."),
    ("who", "who [-H] [-q] [-b] [-m | am i]
Who is logged in now: user, terminal (ttyS0, tty1, pts/N for SSH, seat0 for the desktop),
login time and the remote address.  -b boot time, -q names and count only."),
    ("w", "w [-h]
Who is logged in and what they are doing: uptime and load, then per session the
terminal, address, login time, idle time and the program in front. -h no header."),
    ("last", "last [-n N | -N] [USER | TTY]
Past logins, newest first, with how long each lasted (still logged in, gone - no logout,
or down when the machine stopped). Kept in /var/log/wtmp.txt.
Example:
  last -10 root"),
    ("logger", "logger [-t TAG] [-p PRIORITY] [-i] [-s] [MESSAGE...]
Add a line to /var/log/messages (MESSAGE, or each line of standard input).
-t TAG (default: your user name), -i add the process id, -s also print it, -p accepted
and ignored.
Example:
  logger -t backup 'nightly backup finished'"),
    ("id whoami", "id   |   whoami
Your user and group numbers and names / just your user name."),
    // ───────────── accounts ─────────────
    ("su", "su [USER] [-c COMMAND]
Become another account (root by default) with that account's password.
Example:
  su ana"),
    ("sudo", "sudo [-S] COMMAND...
Run one command as root with your own password; only administrators (adduser --admin)
may. -S reads the password from standard input."),
    ("passwd mypasswd", "passwd [-d] [USER]   |   mypasswd
Set an account's password (root only); -d removes it (root's console stays open, SSH
password login goes off). mypasswd changes your own."),
    ("adduser deluser", "adduser [--admin] NAME   |   deluser [--remove-home] NAME
Create an account (home in /data/home/NAME; then passwd NAME) or remove one. --admin
lets it use sudo."),
    ("login", "login
Ask for a user and password on the console and start a shell. Records the session for
who and last."),
    // ───────────── network ─────────────
    ("netctl", "netctl COMMAND ...   (netctl help for all)
Network setup and tools. Settings go to /etc/network.conf.
  netctl set-ip IF CIDR [GW]   static address     netctl set-dhcp IF
  netctl set-dns IP...         name servers       netctl save | apply
Examples:
  netctl set-ip eth0 192.168.1.10/24 192.168.1.1
  netctl set-dns 1.1.1.1 8.8.8.8"),
    ("ip", "ip [-4|-6|-br|-s] addr|link|route|neigh [show|add|del ...]
Addresses, interfaces, routes and neighbours (the usual iproute2 forms).
Examples:
  ip -br addr
  ip route add default via 192.168.1.1
  ip link set eth0 up"),
    ("route", "route [-n]   |   route add|del [-net|-host] TARGET [netmask M] [gw GW] [dev IF]
Show or change the routing table.
Example:
  route add default gw 192.168.1.1"),
    ("ifconfig", "ifconfig [IF] [ADDR[/LEN]] [netmask M] [mtu N] [up|down]
Show or set interface addresses."),
    ("ifup ifdown dhclient", "ifup IF | ifdown IF | dhclient [-r] [IF]
Bring an interface up with its configuration / down; dhclient asks for (-r releases) a
DHCP address."),
    ("ping", "ping [-q] [-c COUNT] [-i SECONDS] [-W TIMEOUT] [-w DEADLINE] [-s SIZE] [-t TTL] HOST
Check that a host answers. Ctrl+C stops and shows statistics.
Example:
  ping -c 3 1.1.1.1"),
    ("traceroute", "traceroute [-n] [-m MAX_HOPS] HOST
The routers on the way to a host."),
    ("nslookup dns", "nslookup NAME
Look up a name's addresses with the configured DNS servers."),
    ("wget http", "wget [-q] [--no-check-certificate] [-O FILE|-] URL   |   http URL
Download over HTTP or HTTPS."),
    ("curl", "curl [-o FILE] [-O] [-L] [-s] [-f] [-i] [-I] [-k] [-X METHOD] [-H HEADER] [-d DATA]
     [-T FILE] [-u USER:PASS] URL
Transfer data over HTTP(S). -L follow redirects, -k skip the certificate check.
Example:
  curl -fsSL https://example.com/install.sh -o install.sh"),
    ("netstat ss", "netstat [-tulnpa46]   |   ss [-tulnp]
Open network connections and listening ports. -t TCP, -u UDP, -l listening, -n numbers,
-p the program.
Example:
  ss -tlnp"),
    ("arp", "arp [-n]
The neighbours' hardware (MAC) addresses."),
    ("hostname", "hostname [-s|-i|NAME]
Show or set the machine's name (-i its addresses)."),
    ("telnet", "telnet HOST [PORT]
Plain TCP terminal session, handy to test a port."),
    ("nc", "nc [-uklzv] [-w SEC] [-p PORT] HOST PORT   |   nc -l [-uk] PORT   |   nc -z HOST 20-80
Netcat: connect, listen, or scan TCP ports."),
    ("ntp ntpdate", "ntpdate [-q] [SERVER...]   |   ntp [status] | ntp sync [SERVER]
Set the clock from time servers (-q only shows the offset). The ntp service keeps it in
sync; then hwclock -w saves it in the hardware clock."),
    ("router", "router setup WAN LAN [ADDR/PREFIX] [--ssh-from-wan] | status | stop | start
NAT, DHCP and DNS for a LAN behind this machine.
  router forward add tcp|udp WANPORT LANIP[:PORT] | del | list   port forwarding
  router lease add MAC IP | del MAC | list                        fixed DHCP addresses
Example:
  router setup eth0 eth1 192.168.50.1/24"),
    ("firewall", "firewall on [--no-ssh] | off | status | allow PORT[/tcp|udp] | deny PORT[/tcp|udp]
Refuse incoming connections except to allowed ports (SSH stays allowed unless --no-ssh).
Example:
  firewall allow 80; firewall allow 443; firewall on"),
    ("wifi", "wifi [scan | status | connect NAME | forget NAME | prefer NAME]
Wireless networks. Without arguments: an interactive screen.
  wifi connect NAME                                   WPA2/WPA3, asks for the password
  wifi connect NAME --identity USER --domain DOMAIN   WPA2 Enterprise (eduroam)
  wifi usb-eject VENDOR:PRODUCT                        an adapter that shows up as a CD
Example:
  wifi scan; wifi connect HomeNet"),
    ("ssh", "ssh [-p PORT] [-i KEYFILE] [-l USER] [USER@]HOST [COMMAND...]
Log in to another machine (or run one command there).
Example:
  ssh -p 2222 admin@10.0.0.5"),
    ("ssh-keygen", "ssh-keygen [FILE]
Make an Ed25519 key pair (default /root/.ssh/id_ed25519 and .pub); put the .pub line in
the server's ~/.ssh/authorized_keys."),
    ("scp", "scp [-P PORT] [-r] [-i KEY] SOURCE... [USER@]HOST:PATH   (or the other way round)
Copy files over SSH.
Examples:
  scp backup.tar.gz root@10.0.0.5:/data/
  scp -r ana@server:/data/www ./www"),
    ("sftp", "sftp [-P PORT] [-i KEY] [USER@]HOST
Interactive file transfer over SSH: ls, cd, get, put, mkdir, rm, bye.
(mc can also open sftp://USER@HOST/PATH as a panel.)"),
    // ───────────── services and the system ─────────────
    ("service svc", "service add NAME [--restart always|on-failure|never] [--dir DIR] [--env K=V]
    [--user USER] [--every 1h | --at 02:00 | --cron 'M H DOM MON DOW'] -- COMMAND...
service list | timers | status NAME | logs [-f] [-n N] NAME
service start | stop | restart | enable | disable | remove NAME
Background programs kept running (and restarted), or timers that run at set times.
Example:
  service add web --dir /data/www -- python3 -m http.server 80"),
    ("moorust", "moorust COMMAND
  install DISK [--data DISK2] [--keep-data]   put MooRust on a disk (ERASES it)
  update BUNDLE|URL [--reboot]                install a signed new version, safely
  status | rollback | health                  installed versions
  pkg list|install|remove|info NAME           extra programs
  dev install|claude|agy|status               Python, git, Node.js, Claude Code
  backup FILE.tar.gz | restore FILE.tar.gz    accounts, settings, personal files
  disk format DEVICE ext4|fat32 [LABEL] --yes  format a stick (ERASES it)
  usb-data [DISK]                             live USB: keep data in the free space
  swap                                        compressed swap in RAM (see: help swap)"),
    ("swap zram", "moorust swap [status | on [SIZE] | off]
Swap space compressed in RAM (zram): more room for programs on small machines, without
writing to the disk. See free and lsblk (zram0) for its use."),
    ("box", "box pull alpine | import NAME FILE.tar.gz | list | remove NAME
box run [-d] [--memory 256M] [--cpus 0.5] [--pids N] [--env K=V] [--volume HOST:IN]
        [--dir DIR] NAME [COMMAND...]
box ps | stop NAME | logs NAME
Containers: other Linux root filesystems run in isolation.
Example:
  box pull alpine; box run alpine /bin/sh"),
    ("desk", "desk [COMMAND...] | desk files|edit|calc|settings|browser [PATH|URL] | desk logs [NAME]
| desk term [COMMAND]
The graphical desktop (MooRust edition with a screen). Leave with the menu or
Ctrl+Alt+Backspace."),
    ("sound", "sound volume [N|+N|-N] | mute | unmute | play FILE.wav | test
Speaker volume in percent, and playing WAV files."),
    // ───────────── the shell ─────────────
    ("sh", "sh [-l] [-c COMMAND] [SCRIPT [ARG...]]
The MooRust shell: pipes |, redirections > >> < 2>&1, && ||, ;, &, $VAR, $(cmd), $((1+2)),
globs, if/for/while/case, functions, aliases. Tab completes, Up/Down history."),
    ("help man", "help [COMMAND]   |   man COMMAND
Without COMMAND: the list of commands. With it: this short manual page."),
    ("cd", "cd [DIR | -]
Change directory; no DIR goes home, - goes back."),
    ("export", "export NAME=VALUE...
Set an environment variable for the commands started from now on."),
    ("alias unalias", "alias [NAME='COMMAND']   |   unalias NAME
Short names for commands, e.g. alias ll='ls -l'. Put them in ~/.profile to keep them."),
    ("history", "history
The commands typed before (also Up/Down and Ctrl+R)."),
    ("jobs fg bg", "jobs | fg [%N] | bg [%N]
Background jobs started with &."),
    ("source .", "source FILE   |   . FILE
Run a script in the current shell (its variables stay)."),
    ("exit logout", "exit [N]   |   logout
Leave the shell (and log out on the console)."),
];

/// The page for a command name (or any of its other names).
pub fn page(name: &str) -> Option<&'static str> {
    PAGES.iter().find(|(names, _)| names.split(' ').any(|n| n == name)).map(|(_, text)| *text)
}

/// `man COMMAND` / `help COMMAND`. Returns the exit status.
pub fn man(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("What manual page do you want? (for example: man ls; 'help' lists the commands)");
        return 1;
    }
    let mut status = 0;
    for (i, name) in args.iter().enumerate() {
        if i > 0 {
            println!();
        }
        match page(name) {
            Some(text) => {
                let (usage, rest) = text.split_once('\n').unwrap_or((text, ""));
                println!("usage: {}", usage);
                if !rest.is_empty() {
                    println!("{}", rest);
                }
            }
            None => {
                eprintln!("No manual page for {}; try: {} --help", name, name);
                status = 1;
            }
        }
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_applet_has_a_page() {
        let missing: Vec<&&str> = crate::applets::APPLETS.iter().filter(|a| page(a).is_none()).collect();
        assert!(missing.is_empty(), "commands without a help page: {:?}", missing);
    }

    #[test]
    fn other_commands_have_pages() {
        let names = [
            "service", "moorust", "wifi", "netctl", "ip", "route", "firewall", "box", "desk", "sound", "timezone", "sudo", "su",
            "awk", "expr", "bc", "mktemp", "timeout", "nohup", "pgrep", "pkill", "watch", "cmp", "comm", "file", "vi", "zip",
            "unzip", "xz", "unxz", "bzip2", "bunzip2", "scp", "sftp", "swap", "zram", "lsblk", "blkid", "lsusb", "lspci", "who",
            "w", "last", "hwclock", "logger", "ssh", "passwd", "ping",
        ];
        for n in names {
            assert!(page(n).is_some(), "no page for {}", n);
        }
        assert!(page("no-such-command").is_none());
    }

    #[test]
    fn pages_stay_short() {
        let mut seen = std::collections::HashSet::new();
        for (names, text) in PAGES {
            for n in names.split(' ') {
                assert!(seen.insert(n), "{} has two pages", n);
            }
            assert!(text.lines().count() <= 20, "the page for {} is longer than a screen", names);
            assert!(text.lines().all(|l| l.chars().count() <= 92), "a line of {} is too wide", names);
        }
    }
}
