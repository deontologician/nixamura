# GNU nm reads only the first letter of a format's name (`-f p`), and
# LLVM's wants the whole word.
args=()
long() {
  case $1 in
    b*) echo bsd ;;
    p*) echo posix ;;
    s*) echo sysv ;;
    j*) echo just-symbols ;;
    *) echo "$1" ;;
  esac
}
while [ $# -gt 0 ]; do
  case $1 in
    -f | --format)
      if [ $# -gt 1 ]; then args+=("--format=$(long "$2")"); shift; else args+=("$1"); fi ;;
    --format=*) args+=("--format=$(long "${1#--format=}")") ;;
    *) args+=("$1") ;;
  esac
  shift
done
