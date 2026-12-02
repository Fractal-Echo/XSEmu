#pragma once

#include "SaveStore.h"

class AppSettings;
struct RunnerSpec;

namespace SaveTransfer {

struct Target {
    QString runner;
    QString root;
    std::optional<SaveStore::Format> format;
};

struct Backup {
    QString path;
    QDateTime modified;
    QString slot;
};

const QString& titleId();
// One target per runner the launcher knows, custom runners included: the list comes from the
// runner catalog, so a user-added fork is a transfer destination and source like any other.
QList<Target> targets(const AppSettings& settings, const QList<const RunnerSpec*>& runners);
// The save folders of the Cores 0.3.0 shipped and this launcher no longer runs, each one that exists
// on this PC and names no runner in `runners`: "xsemu-core" (XSEmu Core, a VIctory-lineage profile in
// its runner folder) and "xsemu" (the legacy Core, the XCL layout in the data root). They are sources
// only, so a player can carry those saves to a runner; nothing is ever written into them.
QList<Target> retiredTargets(const AppSettings& settings, const QList<const RunnerSpec*>& runners);
// The name a retired target shows under ("XSEmu Core (removed)"); empty for any other id.
QString retiredName(const QString& runner);
QList<Backup> backups(const Target& target, const QString& launcherData);
bool install(const Target& target, const Saves::Snapshot& snapshot, const QString& launcherData,
             const Saves::Progress& progress, QString* error);
bool restore(const Target& target, const Backup& backup, const QString& launcherData,
             const Saves::Progress& progress, QString* error);

}
