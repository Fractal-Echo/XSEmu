#include "SaveStore.h"

#include <QDir>
#include <QDirIterator>
#include <QFile>
#include <QFileInfo>
#include <QHash>
#include <QRegularExpression>
#include <QSaveFile>
#include <QSet>
#include <QStringDecoder>
#include <QTemporaryDir>
#include <QtEndian>

#ifdef Q_OS_WIN
#include <io.h>
#include <qt_windows.h>
#elif defined(Q_OS_UNIX)
#include <unistd.h>
#endif

#include <algorithm>
#include <cerrno>
#include <limits>

using namespace Qt::StringLiterals;

namespace SaveStore {
namespace {

constexpr qsizetype kMaxName = 256;
constexpr qsizetype kMaxDisplay = 64 * 1024;
constexpr qsizetype kMaxBlobs = 1024;
constexpr qint64 kMaxBytes = 256 * 1024 * 1024;
constexpr qint64 kMaxManifest = kMaxDisplay + (kMaxBlobs + 1) * (kMaxName + 4) + 4;
constexpr qsizetype kMaxDirectoryEntries = 4096;
const auto kMarker = u"~xclsave.current"_s;
const auto kSlot0 = u"~xclsave.0"_s;
const auto kSlot1 = u"~xclsave.1"_s;
const auto kStage = u"~xsemu-save-"_s;

struct NativeEntry {
    Entry entry;
    QMap<QString, QString> blobs;
    QString coreSlot;
    quint64 victoryVersion = 0;
    QString readOnly;
};

auto fail(QString& error, const QString& message)
{
    error = message;
    return std::nullopt;
}

bool alphaNumeric(char c)
{
    return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9');
}

QString percentName(const QByteArray& name, Format format)
{
    static constexpr char hex[] = "0123456789ABCDEF";
    const auto escape = [&](char c) {
        const auto b = static_cast<unsigned char>(c);
        const char triplet[] = {'%', hex[b >> 4], hex[b & 15]};
        return QByteArray(triplet, sizeof(triplet));
    };
    QByteArray encoded;
    for (char c : name) {
        if (alphaNumeric(c) || c == '-' || c == '_' || (format == Format::Core && (c == '.' || c == ' ')))
            encoded += c;
        else
            encoded += escape(c);
    }
    if (format == Format::Core && !name.isEmpty()) {
        auto base = name.split('.').first();
        while (base.endsWith(' '))
            base.chop(1);
        base = base.toUpper();
        const bool device = base == "CON" || base == "PRN" || base == "AUX" || base == "NUL"
            || (base.size() == 4 && (base.startsWith("COM") || base.startsWith("LPT"))
                && base[3] >= '0' && base[3] <= '9');
        if (device || QByteArray(name.size(), '.') == name)
            encoded.replace(0, 1, escape(name.front()));
        if (encoded.endsWith('.') || encoded.endsWith(' '))
            encoded.replace(encoded.size() - 1, 1, escape(encoded.back()));
    }
    return QString::fromLatin1(encoded);
}

std::optional<QString> utf8(const QByteArray& bytes)
{
    QStringDecoder decoder(QStringDecoder::Utf8, QStringConverter::Flag::ConvertInitialBom);
    const QString text = decoder.decode(bytes);
    if (decoder.hasError() || text.toUtf8() != bytes || text.contains(QChar::Null))
        return std::nullopt;
    return text;
}

std::optional<QString> decodeName(const QString& physical)
{
    const auto encoded = physical.toUtf8();
    QByteArray bytes;
    const auto hex = [](char c) {
        if (c >= '0' && c <= '9')
            return c - '0';
        if (c >= 'A' && c <= 'F')
            return c - 'A' + 10;
        if (c >= 'a' && c <= 'f')
            return c - 'a' + 10;
        return -1;
    };
    for (qsizetype i = 0; i < encoded.size(); ++i) {
        if (encoded[i] != '%') {
            bytes += encoded[i];
            continue;
        }
        if (encoded.size() - i < 3)
            return std::nullopt;
        const int hi = hex(encoded[i + 1]);
        const int lo = hex(encoded[i + 2]);
        if (hi < 0 || lo < 0)
            return std::nullopt;
        bytes += static_cast<char>((hi << 4) | lo);
        i += 2;
    }
    return utf8(bytes);
}

bool validName(const QString& name, Format format, bool container)
{
    const auto bytes = name.toUtf8();
    const auto decoded = utf8(bytes);
    if (bytes.isEmpty() || bytes.size() > kMaxName || !decoded || *decoded != name)
        return false;
    if (format == Format::Core)
        return percentName(bytes, format).size() <= 255;
    if (!container)
        return true;
    static const QRegularExpression valid(u"\\A(?:[a-zA-Z0-9_/]*/)?[a-zA-Z0-9_.-]+\\z"_s);
    const auto leaf = name.mid(name.lastIndexOf(u'/') + 1);
    return valid.match(name).hasMatch() && !leaf.endsWith(u'.') && !leaf.contains(u".."_s);
}

QString physicalContainer(const QString& name, Format format)
{
    const auto bytes = name.toUtf8();
    const auto encoded = percentName(bytes, format);
    if (format == Format::Core)
        return encoded;
    quint64 hash = UINT64_C(0xcbf29ce484222325);
    for (char c : bytes)
        hash = (hash ^ static_cast<unsigned char>(c)) * UINT64_C(0x100000001b3);
    return encoded.left(100) + u'~' + QString::number(hash, 16).rightJustified(16, u'0');
}

QString hostKey(QString name)
{
    while (name.endsWith(u'.') || name.endsWith(u' '))
        name.chop(1);
    return name.toCaseFolded();
}

bool linked(const QFileInfo& file)
{
    if (file.isSymLink() || file.isJunction())
        return true;
#ifdef Q_OS_WIN
    auto path = QDir::toNativeSeparators(file.absoluteFilePath());
    if (path.startsWith(u"\\\\?\\"_s))
        return true;
    path = path.startsWith(u"\\\\"_s) ? u"\\\\?\\UNC\\"_s + path.mid(2) : u"\\\\?\\"_s + path;
    const auto attributes = GetFileAttributesW(reinterpret_cast<LPCWSTR>(path.utf16()));
    return attributes != INVALID_FILE_ATTRIBUTES && (attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
#else
    return false;
#endif
}

bool accessibleDir(const QFileInfo& file)
{
    return file.isDir() && file.isReadable()
#ifdef Q_OS_UNIX
        && file.isExecutable()
#endif
        ;
}

bool checkedPath(const QString& path, QString& error)
{
    const QFileInfo file(path);
    const auto parent = file.absolutePath();
    if (parent != path && !QDir(path).isRoot() && !checkedPath(parent, error))
        return false;
    if (linked(file) || (file.exists() && !accessibleDir(file))) {
        error = u"The save provider path contains a link or an inaccessible directory."_s;
        return false;
    }
    return true;
}

std::optional<QString> checkedRoot(const QString& providerRoot, QString& error)
{
    const auto normalized = QDir::fromNativeSeparators(providerRoot);
    if (normalized.isEmpty() || normalized.contains(QChar::Null) || normalized.startsWith(u':'))
        return fail(error, u"Invalid save provider root."_s);
#ifdef Q_OS_WIN
    if (normalized.startsWith(u"//?/"_s) || normalized.startsWith(u"//./"_s) || normalized.indexOf(u':', 2) >= 0)
        return fail(error, u"Invalid save provider root."_s);
#endif
    if (normalized.split(u'/').contains(u".."_s))
        return fail(error, u"The save provider root must not contain parent traversal."_s);
    const auto path = QDir::cleanPath(QDir(normalized).absolutePath());
    if (!checkedPath(path, error))
        return std::nullopt;
    return path;
}

std::optional<QList<QFileInfo>> children(const QFileInfo& dir, QString& error)
{
    if (linked(dir) || !accessibleDir(dir))
        return fail(error, u"A save directory is missing, linked or inaccessible."_s);
    QDirIterator it(dir.absoluteFilePath(), QDir::AllEntries | QDir::NoDotAndDotDot | QDir::Hidden | QDir::System);
    QList<QFileInfo> files;
    while (it.hasNext()) {
        if (files.size() == kMaxDirectoryEntries)
            return fail(error, u"A save directory contains too many entries."_s);
        it.next();
        files.append(it.fileInfo());
    }
    return files;
}

using Children = QMap<QString, QFileInfo>;

std::optional<Children> keyedChildren(const QFileInfo& dir, QString& error)
{
    const auto files = children(dir, error);
    if (!files)
        return std::nullopt;
    Children byName;
    for (const auto& file : *files) {
        const auto key = hostKey(file.fileName());
        if (byName.contains(key))
            return fail(error, u"A save directory contains aliased names."_s);
        byName.insert(key, file);
    }
    return byName;
}

std::optional<QByteArray> fileBytes(const QFileInfo& info, const QString& expected, qint64 max, QString& error)
{
    if (info.fileName() != expected || linked(info) || !info.isFile())
        return fail(error, u"A required save file is missing, linked or aliased."_s);
    QFile file(info.absoluteFilePath());
    if (!file.open(QIODevice::ReadOnly))
        return fail(error, u"Could not open a save file."_s);
    const qint64 size = file.size();
    if (size < 0 || size > max)
        return fail(error, u"A save file exceeds the supported size."_s);
    const auto bytes = file.read(size + 1);
    if (file.error() != QFileDevice::NoError || bytes.size() != size)
        return fail(error, u"Could not read a complete save file."_s);
    return bytes;
}

bool addBlob(NativeEntry& native, QSet<QString>& names, const QString& name, const QFileInfo& info, QString& error)
{
    const auto key = name.toCaseFolded();
    if (names.contains(key) || names.size() == kMaxBlobs || linked(info) || !info.isFile()) {
        error = u"A save blob is missing, linked or aliased, or there are too many blobs."_s;
        return false;
    }
    QFile file(info.absoluteFilePath());
    if (!file.open(QIODevice::ReadOnly)) {
        error = u"Could not open a save blob."_s;
        return false;
    }
    const qint64 size = file.size();
    if (size < 0 || size > kMaxBytes - native.entry.bytes) {
        error = u"The save exceeds the supported size."_s;
        return false;
    }
    native.entry.bytes += size;
    native.blobs.insert(name, info.absoluteFilePath());
    names.insert(key);
    return true;
}

bool loadDisplay(NativeEntry& native, const QFileInfo& info, const QString& expected, QString& error)
{
    const auto bytes = fileBytes(info, expected, kMaxDisplay, error);
    if (!bytes)
        return false;
    const auto display = utf8(*bytes);
    if (!display) {
        error = u"The save display name is not valid UTF-8 text."_s;
        return false;
    }
    native.entry.display = *display;
    return true;
}

std::optional<Children> coreStorage(const Children& directory, bool required, QString& error)
{
    const auto b = directory.value(u"b"_s);
    if (b.fileName().isEmpty() && !required)
        return Children{};
    if (b.fileName() != u"b"_s)
        return fail(error, u"The Core blob directory is missing or aliased."_s);
    return keyedChildren(b, error);
}

std::optional<NativeEntry> corePayload(const QFileInfo& directory, const QString& name, bool legacy, QString& error)
{
    const auto layout = keyedChildren(directory, error);
    if (!layout)
        return std::nullopt;
    if (!legacy) {
        for (const auto& file : *layout) {
            const auto physical = file.fileName();
            if (physical != u"b"_s && physical != u"display"_s
                && (!physical.startsWith(u"~xcltmp."_s) || linked(file) || !file.isFile()))
                return fail(error, u"A Core snapshot contains an unexpected file or directory."_s);
        }
    }
    const auto blobs = coreStorage(*layout, !legacy, error);
    if (!blobs)
        return std::nullopt;
    NativeEntry native{{name, name, directory.lastModified()}, {}, {}, 0, {}};
    const auto display = layout->value(u"display"_s);
    if (!display.fileName().isEmpty() && !loadDisplay(native, display, u"display"_s, error))
        return std::nullopt;
    QSet<QString> names;
    for (const auto& file : *blobs) {
        const auto physical = file.fileName();
        if ((physical.startsWith(u"~xcltmp."_s) && (legacy || (!linked(file) && file.isFile())))
            || (legacy && (physical == kSlot0 || physical == kSlot1)))
            continue;
        const auto blob = decodeName(physical);
        if (!blob || !validName(*blob, Format::Core, false) || percentName(blob->toUtf8(), Format::Core) != physical)
            return fail(error, u"A Core blob filename is malformed or aliased."_s);
        if (!addBlob(native, names, *blob, file, error))
            return std::nullopt;
    }
    if (display.fileName().isEmpty() && native.blobs.isEmpty())
        return fail(error, u"The Core save contains no committed data."_s);
    return native;
}

std::optional<NativeEntry> coreEntry(const QFileInfo& directory, const QString& name, QString& error)
{
    const auto layout = keyedChildren(directory, error);
    if (!layout)
        return std::nullopt;
    const auto storage = coreStorage(*layout, false, error);
    if (!storage)
        return std::nullopt;
    const auto marker = storage->value(kMarker);
    if (marker.fileName().isEmpty())
        return corePayload(directory, name, true, error);
    const auto markerBytes = fileBytes(marker, kMarker, kSlot0.size(), error);
    if (!markerBytes)
        return std::nullopt;
    const auto slot = QString::fromLatin1(*markerBytes);
    if (slot != kSlot0 && slot != kSlot1)
        return fail(error, u"The Core save has an invalid active snapshot marker."_s);
    const auto selected = storage->value(slot);
    if (selected.fileName() != slot)
        return fail(error, u"The active Core snapshot directory is missing or aliased."_s);
    auto native = corePayload(selected, name, false, error);
    if (native)
        native->coreSlot = slot;
    return native;
}

std::optional<QString> manifestField(QByteArrayView& bytes, qsizetype max)
{
    if (bytes.size() < 4)
        return std::nullopt;
    const auto length = qFromLittleEndian<quint32>(bytes.data());
    if (length > quint64(max) || length > quint64(bytes.size() - 4))
        return std::nullopt;
    const auto result = utf8(bytes.sliced(4, length).toByteArray());
    bytes = bytes.sliced(qsizetype(length) + 4);
    return result;
}

std::optional<NativeEntry> victoryVersion(const QFileInfo& directory, const QString& parentName, QString& error)
{
    const auto files = keyedChildren(directory, error);
    if (!files)
        return std::nullopt;
    const auto manifest = fileBytes(files->value(u"manifest"_s), u"manifest"_s, kMaxManifest, error);
    if (!manifest)
        return std::nullopt;
    QByteArrayView bytes(*manifest);
    const auto name = manifestField(bytes, kMaxName);
    const auto display = manifestField(bytes, kMaxDisplay);
    if (!name || !display || !validName(*name, Format::Victory, true)
        || physicalContainer(*name, Format::Victory) != parentName)
        return fail(error, u"The runner manifest is invalid or belongs to a different container."_s);
    NativeEntry native{{*name, *display, directory.lastModified()}, {}, {}, 0, {}};
    QSet<QString> names;
    while (!bytes.isEmpty()) {
        const auto blob = manifestField(bytes, kMaxName);
        if (!blob || !validName(*blob, Format::Victory, false))
            return fail(error, u"The runner manifest has an invalid blob name."_s);
        const auto index = QString::number(names.size());
        const auto info = files->value(index);
        if (info.fileName() != index)
            return fail(error, u"A numbered runner blob file is missing or aliased."_s);
        if (!addBlob(native, names, *blob, info, error))
            return std::nullopt;
    }
    if (files->size() != native.blobs.size() + 1)
        return fail(error, u"The runner generation has files not named by its manifest."_s);
    return native;
}

std::optional<NativeEntry> victoryEntry(const QFileInfo& directory, QString& error)
{
    const auto files = keyedChildren(directory, error);
    if (!files)
        return std::nullopt;
    QMap<quint64, QFileInfo> versions;
    for (auto it = files->cbegin(); it != files->cend(); ++it) {
        if (!it.key().startsWith(u'v'))
            continue;
        bool ok = false;
        const auto number = it.key().mid(1).toULongLong(&ok);
        if (ok && number > 0 && it.key() == u'v' + QString::number(number))
            versions.insert(number, it.value());
    }
    for (auto it = versions.constEnd(); it != versions.constBegin();) {
        --it;
        if (it.value().fileName() != u'v' + QString::number(it.key()))
            continue;
        QString reason;
        auto native = victoryVersion(it.value(), directory.fileName(), reason);
        if (native) {
            native->victoryVersion = it.key();
            if (it.key() != versions.lastKey())
                native->readOnly = u"A newer runner generation is damaged. Exporting the last complete generation; some runners cannot load it."_s;
            return native;
        }
    }
    return fail(error, u"No complete runner generation was found."_s);
}

std::optional<NativeEntry> victoryLegacy(const QFileInfo& directory, const QString& name, QString& error)
{
    const auto files = keyedChildren(directory, error);
    if (!files)
        return std::nullopt;
    NativeEntry native{{name, {}, directory.lastModified()}, {}, {}, 0,
                       u"A legacy runner container was found. The launcher can export it but will not overwrite it."_s};
    const auto display = files->value(u".display"_s);
    if (!display.fileName().isEmpty() && !loadDisplay(native, display, u".display"_s, error))
        return std::nullopt;
    QSet<QString> names;
    for (const auto& file : *files) {
        const auto physical = file.fileName();
        if (physical == u".display"_s)
            continue;
        const auto blob = decodeName(physical);
        if (!blob || !validName(*blob, Format::Victory, false)
            || percentName(blob->toUtf8(), Format::Victory) != physical)
            return fail(error, u"The legacy runner container has an unknown or aliased filename."_s);
        if (!addBlob(native, names, *blob, file, error))
            return std::nullopt;
    }
    if (display.fileName().isEmpty() && native.blobs.isEmpty())
        return fail(error, u"The legacy runner container is empty."_s);
    return native;
}

std::optional<NativeEntry> inspect(const QFileInfo& directory, Format format, QString& error)
{
    const auto physical = directory.fileName();
    if (format == Format::Victory && physical.contains(u'~'))
        return victoryEntry(directory, error);
    const auto name = decodeName(physical);
    if (!name || !validName(*name, format, true) || percentName(name->toUtf8(), format) != physical)
        return fail(error, u"A save container name is malformed or aliased."_s);
    return format == Format::Core ? coreEntry(directory, *name, error) : victoryLegacy(directory, *name, error);
}

std::optional<QString> logicalAlias(const QString& physical, Format format)
{
    if (format == Format::Victory && physical.contains(u'~'))
        return std::nullopt;
    const auto decoded = decodeName(physical);
    return decoded ? std::optional<QString>(decoded->toCaseFolded()) : std::nullopt;
}

std::optional<QList<QFileInfo>> targets(const QString& root, Format format, const QString& name, QString& error)
{
    const QFileInfo dir(root);
    QList<QFileInfo> result;
    if (!dir.exists())
        return result;
    const auto files = children(dir, error);
    if (!files)
        return std::nullopt;
    const auto canonical = hostKey(physicalContainer(name, format));
    const auto flat = hostKey(percentName(name.toUtf8(), format));
    const auto logical = name.toCaseFolded();
    for (const auto& info : *files) {
        const auto physical = hostKey(info.fileName());
        if (physical == canonical || physical == flat || logicalAlias(info.fileName(), format) == logical)
            result.append(info);
    }
    if (result.isEmpty()) {
        const QFileInfo direct(QDir(root).filePath(physicalContainer(name, format)));
        const QFileInfo flatPath(QDir(root).filePath(percentName(name.toUtf8(), format)));
        if (linked(direct) || direct.exists() || linked(flatPath) || flatPath.exists())
            return fail(error, u"The destination resolves to an unrecognized filesystem alias."_s);
    }
    return result;
}

std::optional<NativeEntry> checkedEntry(const QList<QFileInfo>& candidates, Format format, const QString& name, QString& error)
{
    if (candidates.size() != 1)
        return fail(error, u"Multiple paths alias this save container."_s);
    auto native = inspect(candidates.first(), format, error);
    if (native && native->entry.name != name)
        return fail(error, u"The requested name aliases a different save container."_s);
    return native;
}

std::optional<Saves::Snapshot> snapshot(const NativeEntry& native, QString& error)
{
    Saves::Snapshot result{native.entry.name, native.entry.display, native.entry.modified, {}};
    qint64 remaining = kMaxBytes;
    for (auto it = native.blobs.cbegin(); it != native.blobs.cend(); ++it) {
        const QFileInfo info(it.value());
        auto bytes = fileBytes(info, info.fileName(), remaining, error);
        if (!bytes)
            return std::nullopt;
        remaining -= bytes->size();
        result.blobs.insert(it.key(), std::move(*bytes));
    }
    return result;
}

bool completeWrite(QFileDevice& file, const QByteArray& bytes, QString& error)
{
    if (file.write(bytes) != bytes.size() || !file.flush()) {
        error = u"Could not write a complete save file: %1"_s.arg(file.errorString());
        return false;
    }
#if defined(Q_OS_WIN) || defined(Q_OS_UNIX)
    int status;
    do {
#ifdef Q_OS_WIN
        status = _commit(file.handle());
#else
        status = fsync(file.handle());
#endif
    } while (status != 0 && errno == EINTR);
    if (status != 0) {
        error = u"Could not flush a complete save file to storage."_s;
        return false;
    }
#endif
    return true;
}

bool writeMarker(const QString& path, const QString& slot, QString& error)
{
    const QFileInfo target(path);
    if (linked(target) || (target.exists() && !target.isFile())) {
        error = u"The Core snapshot marker is linked or is not a regular file."_s;
        return false;
    }
    QSaveFile file(path);
    if (!file.open(QIODevice::WriteOnly | QIODevice::Unbuffered)) {
        error = u"Could not open the Core snapshot marker for replacement: %1"_s.arg(file.errorString());
        return false;
    }
    if (!completeWrite(file, slot.toLatin1(), error))
        return false;
    if (file.commit())
        return true;
    error = u"Could not replace the Core snapshot marker: %1"_s.arg(file.errorString());
    return false;
}

bool stagePayload(const QString& dir, Format format, const Saves::Snapshot& snapshot, QString& error)
{
    const QDir stage(dir);
    if (!QDir().mkpath(format == Format::Core ? stage.filePath(u"b"_s) : dir)) {
        error = u"Could not create the staged save directory."_s;
        return false;
    }
    QByteArray manifest;
    const auto writeFile = [&](const QString& name, const QByteArray& bytes) {
        QFile file(stage.filePath(name));
        if (!file.open(QIODevice::WriteOnly | QIODevice::NewOnly | QIODevice::Unbuffered)) {
            error = u"Could not open a staged save file: %1"_s.arg(file.errorString());
            return false;
        }
        return completeWrite(file, bytes, error);
    };
    const auto append = [&](const QByteArray& field) {
        const auto length = qToLittleEndian(quint32(field.size()));
        manifest.append(reinterpret_cast<const char*>(&length), sizeof(length));
        manifest.append(field);
    };
    if (format == Format::Victory) {
        append(snapshot.name.toUtf8());
        append(snapshot.display.toUtf8());
    }
    qsizetype index = 0;
    for (auto it = snapshot.blobs.cbegin(); it != snapshot.blobs.cend(); ++it) {
        const auto path = format == Format::Core ? u"b/"_s + percentName(it.key().toUtf8(), format)
                                                 : QString::number(index++);
        if (!writeFile(path, it.value()))
            return false;
        if (format == Format::Victory)
            append(it.key().toUtf8());
    }
    return format == Format::Core ? writeFile(u"display"_s, snapshot.display.toUtf8())
                                  : writeFile(u"manifest"_s, manifest);
}

bool publishNew(const QString& root, const QString& path, Format format, const Saves::Snapshot& snapshot, QString& error)
{
    QTemporaryDir temporary(QDir(root).filePath(kStage + u"XXXXXX"_s));
    if (!temporary.isValid()) {
        error = u"Could not create a temporary save directory."_s;
        return false;
    }
    const auto staged = temporary.filePath(u"container"_s);
    const auto generation = format == Format::Core ? u"/b/"_s + kSlot0 : u"/v1"_s;
    if (!stagePayload(staged + generation, format, snapshot, error))
        return false;
    if (format == Format::Core && !writeMarker(staged + u"/b/"_s + kMarker, kSlot0, error))
        return false;
    if (QDir().rename(staged, path))
        return true;
    error = u"Could not publish the staged save container."_s;
    return false;
}

bool publishCore(const QString& path, const NativeEntry& old, const Saves::Snapshot& snapshot, QString& error)
{
    const QDir storage(QDir(path).filePath(u"b"_s));
    if (!storage.exists() && !QDir(path).mkdir(u"b"_s)) {
        error = u"Could not create the Core blob directory."_s;
        return false;
    }
    const auto slot = old.coreSlot == kSlot0 ? kSlot1 : kSlot0;
    const auto destination = storage.filePath(slot);
    const auto contents = keyedChildren(QFileInfo(storage.path()), error);
    if (!contents)
        return false;
    const auto inactive = contents->value(slot);
    const auto direct = QFileInfo(destination);
    const bool occupied = !inactive.fileName().isEmpty();
    if (!occupied && (linked(direct) || direct.exists())) {
        error = u"The inactive Core snapshot resolves to an unrecognized filesystem alias."_s;
        return false;
    }
    if (occupied) {
        if (inactive.fileName() != slot || !corePayload(inactive, snapshot.name, false, error)) {
            error = u"The inactive Core snapshot is damaged. No data was replaced."_s;
            return false;
        }
    }
    QTemporaryDir temporary(storage.filePath(u"~xcltmp.XXXXXX"_s));
    if (!temporary.isValid()) {
        error = u"Could not create a temporary Core snapshot directory."_s;
        return false;
    }
    const auto staged = temporary.filePath(u"snapshot"_s);
    const auto parked = temporary.filePath(u"previous"_s);
    if (!stagePayload(staged, Format::Core, snapshot, error))
        return false;
    if (occupied && !QDir().rename(destination, parked)) {
        error = u"Could not set aside the inactive Core snapshot."_s;
        return false;
    }
    if (QDir().rename(staged, destination)) {
        if (writeMarker(storage.filePath(kMarker), slot, error))
            return true;
        if (!QDir().rename(destination, staged)) {
            temporary.setAutoRemove(false);
            return false;
        }
    } else {
        error = u"Could not publish the inactive Core snapshot."_s;
    }
    if (occupied && !QDir().rename(parked, destination))
        temporary.setAutoRemove(false);
    return false;
}

bool publishVictory(const QString& path, quint64 current, const Saves::Snapshot& snapshot, QString& error)
{
    if (current == std::numeric_limits<quint64>::max()) {
        error = u"The runner generation number is exhausted."_s;
        return false;
    }
    const QDir container(path);
    QTemporaryDir temporary(container.filePath(kStage + u"XXXXXX"_s));
    if (!temporary.isValid()) {
        error = u"Could not create a temporary runner generation directory."_s;
        return false;
    }
    const auto staged = temporary.filePath(u"generation"_s);
    if (!stagePayload(staged, Format::Victory, snapshot, error))
        return false;
    if (QDir().rename(staged, container.filePath(u'v' + QString::number(current + 1))))
        return true;
    error = u"Could not publish the staged runner generation."_s;
    return false;
}

}

QList<Entry> list(const QString& providerRoot, Format format, QString* warning)
{
    QString local;
    QString& notice = warning ? *warning : local;
    notice.clear();
    QList<Entry> result;
    const auto root = checkedRoot(providerRoot, notice);
    if (!root || !QFileInfo::exists(*root))
        return result;
    const auto files = children(QFileInfo(*root), notice);
    if (!files)
        return result;
    QHash<QString, qsizetype> physicalCounts;
    QHash<QString, qsizetype> logicalCounts;
    for (const auto& file : *files) {
        ++physicalCounts[hostKey(file.fileName())];
        if (const auto logical = logicalAlias(file.fileName(), format))
            ++logicalCounts[*logical];
    }
    for (const auto& file : *files) {
        const auto physical = file.fileName();
        if (physical.startsWith(kStage) || (format == Format::Victory && physical.endsWith(u".gone"_s)))
            continue;
        QString error;
        auto native = inspect(file, format, error);
        if (!native) {
            if (notice.isEmpty())
                notice = error;
            continue;
        }
        const auto name = native->entry.name;
        const auto canonical = hostKey(physicalContainer(name, format));
        const auto flat = hostKey(percentName(name.toUtf8(), format));
        const auto logicalCount = logicalCounts.value(name.toCaseFolded());
        const bool aliased = format == Format::Core
            ? logicalCount != 1 || physicalCounts.value(flat) != 1
            : logicalCount + physicalCounts.value(canonical) != 1
                || physicalCounts.value(flat) != (native->victoryVersion == 0 ? 1 : 0);
        if (aliased) {
            notice = u"Multiple paths alias a save container. Those entries were skipped."_s;
            continue;
        }
        if (notice.isEmpty())
            notice = native->readOnly;
        result.append(native->entry);
    }
    std::sort(result.begin(), result.end(), [](const Entry& a, const Entry& b) { return a.name < b.name; });
    return result;
}

bool exists(const QString& providerRoot, Format format, const QString& name)
{
    if (!validName(name, format, true))
        return false;
    QString error;
    const auto root = checkedRoot(providerRoot, error);
    if (!root)
        return false;
    const auto candidates = targets(*root, format, name, error);
    return !candidates || !candidates->isEmpty();
}

std::optional<Saves::Snapshot> read(const QString& providerRoot, Format format, const QString& name, QString* error)
{
    QString local;
    QString& why = error ? *error : local;
    why.clear();
    if (!validName(name, format, true))
        return fail(why, u"Invalid save container name."_s);
    const auto root = checkedRoot(providerRoot, why);
    if (!root)
        return std::nullopt;
    const auto candidates = targets(*root, format, name, why);
    if (!candidates)
        return std::nullopt;
    if (candidates->isEmpty())
        return fail(why, u"Save container not found."_s);
    const auto native = checkedEntry(*candidates, format, name, why);
    return native ? snapshot(*native, why) : std::nullopt;
}

std::optional<Saves::Snapshot> readContainer(const QString& directory, Format format, QString* error)
{
    QString local;
    QString& why = error ? *error : local;
    why.clear();
    const auto path = checkedRoot(directory, why);
    if (!path)
        return std::nullopt;
    const auto native = inspect(QFileInfo(*path), format, why);
    return native ? snapshot(*native, why) : std::nullopt;
}

bool write(const QString& providerRoot, Format format, const Saves::Snapshot& snapshot, QString* error)
{
    QString local;
    QString& why = error ? *error : local;
    why.clear();
    const auto display = snapshot.display.toUtf8();
    const auto decodedDisplay = utf8(display);
    if (!validName(snapshot.name, format, true) || display.size() > kMaxDisplay
        || !decodedDisplay || *decodedDisplay != snapshot.display
        || snapshot.blobs.size() > kMaxBlobs) {
        why = u"The save has invalid metadata or too many blobs."_s;
        return false;
    }
    QSet<QString> names;
    qint64 remaining = kMaxBytes;
    for (auto it = snapshot.blobs.cbegin(); it != snapshot.blobs.cend(); ++it) {
        const auto key = it.key().toCaseFolded();
        if (!validName(it.key(), format, false) || names.contains(key) || it.value().size() > remaining) {
            why = u"The save has an invalid or aliased blob name, or exceeds the supported size."_s;
            return false;
        }
        names.insert(key);
        remaining -= it.value().size();
    }
    const auto root = checkedRoot(providerRoot, why);
    if (!root)
        return false;
    const auto candidates = targets(*root, format, snapshot.name, why);
    if (!candidates)
        return false;
    if (candidates->isEmpty()) {
        if (!QDir().mkpath(*root)) {
            why = u"Could not create the save provider directory."_s;
            return false;
        }
        return publishNew(*root, QDir(*root).filePath(physicalContainer(snapshot.name, format)), format, snapshot, why);
    }
    const auto old = checkedEntry(*candidates, format, snapshot.name, why);
    if (!old)
        return false;
    if (!old->readOnly.isEmpty()) {
        why = old->readOnly;
        return false;
    }
    const auto path = candidates->first().absoluteFilePath();
    return format == Format::Core ? publishCore(path, *old, snapshot, why)
                                  : publishVictory(path, old->victoryVersion, snapshot, why);
}

}
