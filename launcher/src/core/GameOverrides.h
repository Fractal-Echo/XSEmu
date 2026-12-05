#pragma once

#include <QJsonArray>
#include <QList>
#include <QStringList>
#include <QVariant>

class AppSettings;
struct RunnerSpec;

// The rows of Game details' Per-game overrides card, by what the game's runner takes. Every runner
// gets the console. A third-party runner adds its switches (RunnerSpec::options; Default is its
// choice on the Runners page) and its per-game choices (RunnerSpec::settings; Default is its own).
// The protocol Core adds the overlay, the quality preset (off until a Core reads it), and the settings it
// declares (protocol v2), which go into the game's Paths::coreSettingsToml, where F3 changes land too.
// No runner: the console only. Default never stores a value: it takes the choice away.
namespace GameOverrides {

enum class Kind {
    Console,       // AppSettings::gameOverrides "device_type"
    Launcher,      // a gameOverrides key the launcher reads itself ("overlay", "qualityPreset")
    RunnerOption,  // gameOverrides under AppSettings::gameOptionKey
    RunnerSetting, // gameOverrides under the setting's key
    Core,          // a Core setting id in the game's core-settings.toml
};

struct Row {
    Kind kind = Kind::Launcher;
    QString key;   // where the choice is kept (see Kind)
    QString group; // a heading above the first row of each group; empty for none
    QString label;
    QString help;  // the row's tooltip
    // A choice: labels[0] is "Default…" and values[0] is invalid; a stored value none of the values
    // matches is added at the end so it shows. Empty for a number.
    QStringList labels;
    QVariantList values;
    int current = 0;
    // A number (the Core's int and float settings), shown as a field: the stored value, invalid at
    // Default, its range and the field's placeholder ("Default (4 Hz)").
    bool isNumber = false;
    QVariant number;
    QString numberDefault;
    double min = 0;
    double max = 0;
    bool integer = true;
    // False for the quality preset while no Core reads its switches (GraphicsPreset::supported):
    // shown, but off, and a stored preset counts for nothing.
    bool enabled = true;

    bool overridden() const { return isNumber ? number.isValid() : current > 0; }
};

QList<Row> rows(const AppSettings& settings, const QString& titleId, const RunnerSpec* runner);

// Stores value for the row (an invalid value is Default: the choice is taken away). A number is
// clamped into the row's range. False when the Core's settings file cannot be written.
bool choose(AppSettings& settings, const QString& titleId, const Row& row, const QVariant& value);

// The Core settings the card offers before a Core has sent its schema: ray tracing, which the Core
// declares as gpu.raytracing (off by default; read when the title starts).
QJsonArray fallbackCoreSchema();

}
