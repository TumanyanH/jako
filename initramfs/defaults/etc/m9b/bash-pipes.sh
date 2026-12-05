# SPDX-License-Identifier: GPL-2.0-only
# Bash with other programs: fork, exec, pipes, redirections, wait.
seq 1 20 | sort -rn | head -3
echo hello world | tr a-z A-Z
n=$(seq 1 100 | wc -l)
echo "lines: $n"
printf 'b\na\nc\na\n' > list.txt
sort list.txt | uniq | tr '\n' ' '
echo
grep -c a list.txt
while read -r line; do echo "got $line"; done < list.txt
seq 1 5 | while read -r k; do echo "sq $((k * k))"; done
(
    echo sub
    exit 4
)
echo "subshell status $?"
false | true
echo "pipe status ${PIPESTATUS[*]}"
yes | head -2
ls
echo done > out.txt
cat out.txt
sleep 0 &
wait $!
echo "waited $?"
echo "$(basename /a/b/c.txt .txt) $(dirname /a/b/c.txt)"
