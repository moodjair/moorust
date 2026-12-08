# Shell behaviour checks, run by tests/host.py with the MooRust shell.
t() { exp=$2; got=$(eval "$1" 2>&1); if [ "$got" = "$exp" ]; then pass=$((pass+1)); else echo "FAIL: $1 => [$got] want [$exp]"; fail=$((fail+1)); fi; }
pass=0; fail=0
t 'x=5; echo $(echo $x)' 5
t 'f() { echo "a=$1 n=$#"; }; echo "[$(f 1 2)]"' '[a=1 n=2]'
t 'echo hello | tr a-z A-Z' HELLO
t 'yes | head -n 3 | wc -l' 3
t 'yes | while read l; do echo got $l; break; done' 'got y'
t 'printf "1\n2\n3\n" | while read n; do echo -n $n; done' 123
t 'for i in {1..4}; do echo -n $i; done' 1234
t 'i=0; while [ $i -lt 3 ]; do i=$((i+1)); done; echo $i' 3
t 'case foo.rs in *.c) echo c;; *.rs) echo rust;; esac' rust
t 'if false; then echo a; elif true; then echo b; fi' b
t 'v=/a/b/c.txt; echo ${v##*/} ${v%.txt} ${#v} ${u:-def}' 'c.txt /a/b/c 10 def'
t 'a="x  y"; for w in $a; do echo -n "<$w>"; done; for w in "$a"; do echo -n "<$w>"; done' '<x><y><x  y>'
t 'echo a > f; echo b >> f; cat < f' 'a
b'
t 'ls nofile > o 2>&1; echo $?; grep -c nofile o' '2
1'
t 'cat <<E
v=$((6*7))
E' 'v=42'
t '(cd /; pwd); basename $(pwd)' '/
work'
t 'false && echo no || echo yes; ! true; echo $?' 'yes
1'
t 'sleep 0.2 & wait; echo $?' 0
t '{ echo a; echo b; } | sort -r' 'b
a'
t 'echo "b 2
a 10
c 1" | sort -k2 -n | cut -d" " -f1 | tr -d "\n"' cba
t 'echo aaa | sed "s/a/b/2"' aba
t 'echo "k=v" | sed -E "s/(.)=(.)/\2=\1/"' 'v=k'
t 'printf "x\ny\nx\n" | sort | uniq -c | sed "s/^ *//"' '2 x
1 y'
t 'mkdir -p d/e; touch d/e/1.log d/2.txt; find d -name "*.log"' d/e/1.log
t 'cp -r d d2; ls d2/e; mv d2 d3; ls d3 | wc -l' '1.log
2'
t 'cp -r d d/inside >/dev/null 2>&1; echo $?; ls d | wc -l' '1
2'
t 'cp f f 2>/dev/null; echo $?; wc -l < f' '1
2'
t 'find d3 -bogus -delete >/dev/null 2>&1; echo $?; ls d3 | wc -l' '1
2'
t 'ln -s d3 lnk; rm lnk; ls d3 | wc -l' 2
t 'chmod 600 f; chmod u+x f; test -x f && echo x' x
t 'ls d3/*.txt; echo nomatch*' 'd3/2.txt
nomatch*'
t 'find d3 -type f | xargs -n1 basename | sort | tr "\n" ,' '1.log,2.txt,'
t 'printf "%05d|%-4s|%x\n" 42 ab 255' '00042|ab  |ff'
t 'seq 3 | tail -n 2 | tr "\n" .' '2.3.'
t 'echo abc | sha256sum | cut -c1-8' edeaaff3
t 'grep -rn "^b" f' 'f:2:b'
t 'echo foo123bar | grep -oE "[0-9]+"' 123
t 'set -- a "b c"; for x in "$@"; do echo -n "[$x]"; done' '[a][b c]'
t 'alias hi="echo hey"
hi there' 'hey there'
t 'trap "echo bye" EXIT; exit 0' bye
t 'echo x | read v; echo "[$v]"' '[]'
t 'read a b <<< "one two three"; echo "$b"' 'two three'
t 'sh -c "echo \$0 \$1" zero one' 'zero one'
echo "pass=$pass fail=$fail"
[ $fail = 0 ]
