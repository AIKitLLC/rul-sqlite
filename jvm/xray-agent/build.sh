#!/usr/bin/env bash
# Build the X-Ray JVM agent + fixtures (Slice 2 of issue #100).
#
# No Maven/Gradle: the only dependency is ASM (core + commons),
# fetched once from Maven Central into .deps/ and verified against
# pinned SHA-256 digests (themselves cross-checked against Maven
# Central's published SHA-1 at pin time). Everything else is javac
# and jar from the JDK. Requires JDK 21+.
set -euo pipefail
cd "$(dirname "$0")"

ASM_VERSION=9.7.1
ASM_SHA256=8cadd43ac5eb6d09de05faecca38b917a040bb9139c7edeb4cc81c740b713281
ASM_COMMONS_SHA256=9a579b54d292ad9be171d4313fd4739c635592c2b5ac3a459bbd1049cddec6a0
DEPS=.deps
BUILD=build
CENTRAL=https://repo1.maven.org/maven2/org/ow2/asm

fetch() { # name sha256
    local name=$1
    local sha=$2
    local jar="$DEPS/$name-$ASM_VERSION.jar"
    if [ ! -f "$jar" ]; then
        curl -sSL -o "$jar" "$CENTRAL/$name/$ASM_VERSION/$name-$ASM_VERSION.jar"
    fi
    echo "$sha  $jar" | sha256sum -c - >/dev/null || {
        echo "SHA-256 mismatch for $jar (expected $sha)" >&2; exit 1; }
}

mkdir -p "$DEPS" "$BUILD/classes"
fetch asm "$ASM_SHA256"
fetch asm-commons "$ASM_COMMONS_SHA256"

JAVAC=javac
JAR=jar
if [ -n "${JAVA_HOME:-}" ]; then
    JAVAC="$JAVA_HOME/bin/javac"
    JAR="$JAVA_HOME/bin/jar"
fi

CP="$DEPS/asm-$ASM_VERSION.jar:$DEPS/asm-commons-$ASM_VERSION.jar"
find src -name '*.java' > "$BUILD/sources.txt"
"$JAVAC" -g -cp "$CP" -d "$BUILD/classes" @"$BUILD/sources.txt"

cat > "$BUILD/manifest.mf" <<'EOF'
Manifest-Version: 1.0
Premain-Class: xray.agent.XRayAgent
Can-Redefine-Classes: false
Can-Retransform-Classes: true
EOF
"$JAR" --create --file "$BUILD/xray-agent.jar" --manifest "$BUILD/manifest.mf" -C "$BUILD/classes" .

echo "built $BUILD/xray-agent.jar (classes in $BUILD/classes)"
