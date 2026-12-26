#!/bin/sh
# Stands in for the macOS picture helper: the "picture" on stdin says what to do.
# printf where the answer holds \n: echo turns it into a line break in some shells.
picture=$(/bin/cat)
case "$picture" in
  "") echo '{"available":"26A1"}' ;;
  *photo*) printf '%s' '{"kind":"photograph","description":"A bird [red]\non a rock."}' ;;
  *chart*) echo '{"kind":"chart","description":"Sales rise to 900."}' ;;
  *refused*) echo '{"refused":"the model will not describe it"}' ;;
  *hang*) exec /bin/sleep 60 ;;
  *silent*) echo '{"kind":"photograph","description":" "}' ;;
  *junk*) echo 'not json' ;;
  *flood*) /usr/bin/head -c 1000000 /dev/zero ;;
  *turns*)
    lock=${picture#turns }
    /bin/mkdir "$lock" || { echo '{"kind":"photograph","description":"overlap"}'; exit 0; }
    /bin/sleep 0.2
    /bin/rmdir "$lock"
    echo '{"kind":"photograph","description":"alone"}' ;;
  *) exit 3 ;;
esac
