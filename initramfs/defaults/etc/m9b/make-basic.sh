# SPDX-License-Identifier: GPL-2.0-only
# GNU make: rules, automatic variables, recipes through /bin/sh.
cat > Makefile <<'END'
all: greeting.txt count.txt
	@echo "all done"
greeting.txt: name.txt
	@echo "building $@ from $<"
	@printf 'Hello, %s!\n' "$$(cat $<)" > $@
count.txt: greeting.txt
	@wc -c < $< > $@
name.txt:
	@echo Jako > $@
.PHONY: clean
clean:
	@rm -f greeting.txt count.txt name.txt
END
make
cat greeting.txt count.txt
make
make clean
ls
make -s count.txt
cat count.txt
