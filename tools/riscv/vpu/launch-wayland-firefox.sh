#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
export GTK_IM_MODULE=fcitx
export QT_IM_MODULE=fcitx
export XMODIFIERS=@im=fcitx
exec /usr/local/bin/es-firefox --profile /home/asterinas/.mozilla/asterinas-browser-web https://www.baidu.com/
