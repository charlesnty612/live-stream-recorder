# Build biliup's web-ui
FROM node:lts AS webui-builder
# 只构建当前上下文源码；缺源码/清单直接失败，不再隐式 git clone 上游。
COPY . /biliup
RUN set -eux; \
	test -f /biliup/crates/biliup-cli/Cargo.toml; \
	test -f /biliup/package.json; \
	test -f /biliup/web/package.json

WORKDIR /biliup
# 根与 web 独立安装依赖，优先 npm ci。
RUN set -eux; \
	npm ci; \
	npm ci --prefix web; \
	npm run build;


# The service runs the native CLI; the Python distribution only provides APIs.
FROM rust:latest AS binary-builder
COPY --from=webui-builder /biliup /biliup
WORKDIR /biliup
# 随包字体不进仓库：镜像里按固定 SHA-256 取回，来源与 CI、发布包一致
RUN set -eux; dir=crates/biliup-cli/assets/render-tools/fonts; mkdir -p "$dir"; curl -fsSL --retry 3 -o "$dir/NotoSansSC-Regular.otf" 'https://raw.githubusercontent.com/notofonts/noto-cjk/f8d157532fbfaeda587e826d4cd5b21a49186f7c/Sans/OTF/SimplifiedChinese/NotoSansCJKsc-Regular.otf'; echo "2c76254f6fc379fddfce0a7e84fb5385bb135d3e399294f6eeb6680d0365b74b  $dir/NotoSansSC-Regular.otf" | sha256sum -c -; curl -fsSL --retry 3 -o "$dir/NotoEmoji.ttf" 'https://raw.githubusercontent.com/google/fonts/47d54ca1ebb14fd864695f1d39dc734f39017c33/ofl/notoemoji/NotoEmoji%5Bwght%5D.ttf'; echo "de6c18832938afc99caf132b39d6a30a19bac7f2e812e28db2535b4608d27551  $dir/NotoEmoji.ttf" | sha256sum -c -
RUN cargo build --locked --release -p biliup-cli --bin biliup

FROM python:3.13-slim-trixie AS biliup
ENV TZ="Asia/Shanghai" LANG="C.UTF-8" LANGUAGE="C.UTF-8" LC_ALL="C.UTF-8"
RUN pip3 install --no-cache-dir "yt-dlp>=2025.7.21" "streamlink>=7.5.0"
EXPOSE 19159/tcp
# BUG-39：非 root 用户须在 VOLUME 声明前完成 /opt 属主设置；
# VOLUME 之后的构建步骤对 /opt 的改动会被丢弃，运行时卷会回到 root:root。
RUN set -eux; \
	groupadd -g 1000 biliup; \
	useradd -u 1000 -g biliup -d /opt biliup; \
	chown -R biliup:biliup /opt
VOLUME /opt
COPY --from=binary-builder /biliup/target/release/biliup /usr/local/bin/biliup
COPY --from=binary-builder /biliup/crates/biliup-cli/assets/render-tools /usr/local/bin/render-tools
RUN set -eux; \
	packages="ca-certificates libssl3t64 libva-drm2"; \
	if [ "$(dpkg --print-architecture)" = "amd64" ]; then \
		# 完整 iHD 驱动提供 Intel VAAPI 编码；Debian 仅在 x86 平台提供此包。
		sed -i 's/Components: main$/Components: main non-free/' /etc/apt/sources.list.d/debian.sources; \
		packages="$packages intel-media-va-driver-non-free"; \
	fi; \
	apt-get update; \
	apt-get install -y --no-install-recommends $packages; \
	rm -rf /var/lib/apt/lists/*

COPY config/versions.env /tmp/versions.env
RUN set -eux; \
	. /tmp/versions.env; \
	savedAptMark="$(apt-mark showmanual)"; \
	useApt=false; \
	arch="$(dpkg --print-architecture)"; arch="${arch##*-}"; \
	apt-get update; \
	if [ "$arch" = "amd64" ]; then \
		apt-get install -y --no-install-recommends intel-gpu-tools; \
	fi; \
	apt-get install -y --no-install-recommends \
		wget \
		curl \
		xz-utils \
	; \
	apt-mark auto '.*' > /dev/null; \
	apt-mark manual curl  wget; \
	if [ "$arch" = "amd64" ]; then \
		apt-mark manual intel-gpu-tools; \
	fi; \
	\
	# 固定 FFmpeg 到确定版本并校验 SHA-256：
	# latest 是滚动 tag，资产每日重建，既不可复现也无法防篡改。
	# 只能固定到「每月最后一天」的 autobuild：BtbN 长期保留月末构建，
	# 其余每日构建约两周后删除，固定到它们会让镜像构建 404。
	# tag/版本/各平台摘要来自单一来源 config/versions.env，与桌面构建同源。
	url="https://github.com/BtbN/FFmpeg-Builds/releases/download/${FFMPEG_TAG}/ffmpeg-${FFMPEG_VERSION}-"; \
	case "$arch" in \
		'amd64') \
			url="${url}linux64-gpl-${FFMPEG_BRANCH}.tar.xz"; \
			sha256="$FFMPEG_LINUX64_SHA256"; \
		;; \
		'arm64') \
			url="${url}linuxarm64-gpl-${FFMPEG_BRANCH}.tar.xz"; \
			sha256="$FFMPEG_LINUXARM64_SHA256"; \
		;; \
		*) \
			useApt=true; \
		;; \
	esac; \
	\
	if [ "$useApt" = true ] ; then \
		apt-get install -y --no-install-recommends \
			ffmpeg \
		; \
	else \
		wget -O ffmpeg.tar.xz "$url" --progress=dot:giga; \
		echo "$sha256  ffmpeg.tar.xz" | sha256sum -c -; \
		tar -xJf ffmpeg.tar.xz -C /usr/local --strip-components=1; \
		rm -rf \
			/usr/local/doc \
			/usr/local/man; \
		rm -rf \
			/usr/local/bin/ffplay; \
		rm -rf \
			ffmpeg*; \
		chmod a+x /usr/local/* ; \
	fi; \
	\
	# Clean up \
	[ -z "$savedAptMark" ] || apt-mark manual $savedAptMark; \
	apt-get purge -y --auto-remove -o APT::AutoRemove::RecommendsImportant=false; \
	rm -rf \
		/tmp/* \
		/var/cache/* \
		/var/lib/apt/lists/* \
		/var/tmp/* \
		/var/log/* \
	;

# BUG-39：默认以非特权用户运行（用户与 /opt 属主已在 VOLUME 前配置）。
USER biliup
WORKDIR /opt

ENTRYPOINT ["biliup"]
# 容器内必须监听 0.0.0.0，否则宿主机的端口映射无法转发进容器。
# CLI 默认的 127.0.0.1 只适用于直接在本机运行的场景。
CMD ["server", "--bind", "0.0.0.0", "--auth"]
