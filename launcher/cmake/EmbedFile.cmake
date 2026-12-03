# Writes OUT, a C++ source whose runnerCatalogBuiltIn() returns the bytes of IN: how runners/catalog.json
# is built into the launcher as the list it falls back to (RunnerCatalog::builtIn). Run with
# cmake -DIN=<file> -DOUT=<file.cpp> -P EmbedFile.cmake.
file(READ "${IN}" hex HEX)
string(LENGTH "${hex}" length)
math(EXPR size "${length} / 2")
string(REGEX REPLACE "([0-9a-f][0-9a-f])" "0x\\1," bytes "${hex}")
string(REGEX REPLACE "((0x[0-9a-f][0-9a-f],){32})" "\\1\n" bytes "${bytes}")
file(WRITE "${OUT}.tmp" "// Generated from runners/catalog.json by launcher/cmake/EmbedFile.cmake. Do not edit.\n#include <QByteArray>\n\nnamespace {\nconst unsigned char kBytes[${size} + 1] = {\n${bytes}0};\n}\n\nQByteArray runnerCatalogBuiltIn() { return QByteArray::fromRawData(reinterpret_cast<const char*>(kBytes), ${size}); }\n")
file(COPY_FILE "${OUT}.tmp" "${OUT}" ONLY_IF_DIFFERENT)
file(REMOVE "${OUT}.tmp")
