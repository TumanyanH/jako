# SPDX-License-Identifier: GPL-2.0-only
# Bash itself: variables, arithmetic, functions, arrays, strings, here-docs.
x=6
y=7
echo "product: $((x * y))"
for i in 1 2 3; do printf '%s-' "$i"; done
echo
f() {
    local a=$1
    echo "f got $a with ${#a} chars"
    return 3
}
f hello
echo "status $?"
arr=(alpha beta gamma)
echo "${arr[1]} ${#arr[@]} ${arr[*]:1}"
case "$x" in
    6) echo six ;;
    *) echo other ;;
esac
s="Hello, Jako"
echo "${s/Jako/World} ${s,,} ${s^^} ${s:7}"
declare -A m
m[one]=1
m[two]=2
echo "two is ${m[two]}"
cat <<END
here-doc says $x
END
i=0
while ((i < 5)); do ((i++)); done
echo "i=$i"
echo "$((2 ** 10))"
[[ "abc" == a* ]] && echo glob-match
set -- a b c
echo "$# $2"
printf '%05.1f|%-4s|%x\n' 3.14159 ab 255
