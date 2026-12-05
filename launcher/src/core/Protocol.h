#pragma once

#include <QByteArray>
#include <QJsonArray>
#include <QJsonObject>
#include <QJsonValue>
#include <QList>
#include <QString>
#include <QStringList>

#include <optional>
#include <variant>

// The JSON lines of docs/launcher-protocol.md (v1 and v2's settings), in one place. Parse emulator lines with
// Protocol::parse; build launcher lines with the Command helpers. Unknown fields are ignored,
// unknown messages parse to Protocol::Unknown, lines that are not JSON objects to Protocol::Invalid.
namespace Protocol {

constexpr int kVersion = 2; // a hello may say 1 (no settings) or 2

// ---- game control channel (run --control-pipe) ----

struct Hello {
    int proto = 0;
    qint64 pid = 0;
    QString version;
    QString title;
    QString deviceType;
    QString hwnd; // hex, empty without --host-hwnd
};

enum class GameState { Booting, Running, Paused, Stopping, Unknown };

struct State {
    GameState state = GameState::Unknown;
    QString raw;
};

// Fields the emulator cannot measure are left out of the line, so each is optional.
struct Stats {
    std::optional<double> fps;
    std::optional<double> frameMs;
    std::optional<qint64> ramFreeMb;
    std::optional<qint64> vramUsedMb;
    std::optional<qint64> vramBudgetMb;
    std::optional<qint64> stalls;
    std::optional<double> worstMs;
    std::optional<qint64> pipelines;
    std::optional<qint64> compiling;
};

struct Key {
    QString key; // F1, F3, F11, Escape
};

// ---- v2 settings (the Core's schema and live values) ----

enum class SettingType { Bool, Int, Float, Choice, Unknown };
enum class SettingApply { Live, Restart, Unknown };

struct SettingDef {
    QString id; // "present.frame_cap"
    QString group;
    QString label;
    QString help;
    SettingType type = SettingType::Unknown;
    QString rawType;
    SettingApply apply = SettingApply::Unknown;
    QJsonValue defaultValue;
    std::optional<double> min; // int and float
    std::optional<double> max;
    QString unit;
    QStringList options; // choice: a value is one of these names
};

// One entry of a settings schema, as the Core writes it.
SettingDef settingDef(const QJsonObject& o);

// The schema and every value by id, after hello and on {"cmd":"settings"}.
struct Settings {
    QList<SettingDef> schema;
    QJsonArray schemaJson; // the schema as sent, for AppSettings::coreSettingsSchema
    QJsonObject values;
};

// A value changed, whoever changed it; the value is the one the Core applied (clamped).
struct Setting {
    QString id;
    QJsonValue value;
    QString source; // overlay, launcher
};

struct SettingError {
    QString id;
    QString message;
};

enum class ExitReason { Stopped, TitleExit, Crash, DeviceRemoved, Error, Unknown };

struct Exit {
    int code = 0;
    ExitReason reason = ExitReason::Unknown;
    QString rawReason;
    QString message;
};

// ---- warm-up (warm-up --progress-json) ----

struct WarmupStart {
    qint64 total = 0;
    bool full = false;
    int threads = 0;
};

struct WarmupProgress {
    qint64 done = 0;
    qint64 total = 0;
    double keysPerS = 0;
    std::optional<qint64> etaS;
    std::optional<qint64> ramFreeMb;
    int giantsCompiling = 0;
    int inFlight = 0;
    qint64 failed = 0;
    QString phase;
    bool pausedForRam = false;
};

struct WarmupDone {
    qint64 built = 0;
    qint64 failed = 0;
    qint64 left = -1; // pipelines this pass did not build; -1: the emulator did not say
    qint64 tooBig = 0;
    double tookS = 0;
    bool complete = false;
    bool cancelled = false;
    int code = 0;
};

struct Error {
    QString message;
};

struct Unknown {
    QString ev;
};

struct Invalid {
    QString reason;
};

using Event = std::variant<Invalid, Unknown, Hello, State, Stats, Key, Exit, Settings, Setting, SettingError, WarmupStart, WarmupProgress, WarmupDone, Error>;

Event parse(const QByteArray& line);

GameState gameStateFromString(const QString& s);
QString toString(GameState s);
ExitReason exitReasonFromString(const QString& s);
QString toString(ExitReason r);
SettingType settingTypeFromString(const QString& s);

// Launcher -> emulator lines, each ending in '\n'.
namespace Command {
QByteArray pause();
QByteArray resume();
QByteArray stop();
QByteArray overlay(bool on);
QByteArray focus();
QByteArray cancel(); // warm-up stdin
QByteArray set(const QString& id, const QJsonValue& value); // v2
QByteArray settings();                                     // v2: ask for the schema and values again
}

}
