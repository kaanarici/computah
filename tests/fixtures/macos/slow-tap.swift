// Stands in for a keyboard tool that holds every key for a while: slow-tap <ms> <hid|session>
import Cocoa
let hold = UInt(CommandLine.arguments[1])! * 1000
let tap = CGEvent.tapCreate(
  tap: CommandLine.arguments[2] == "hid" ? .cghidEventTap : .cgSessionEventTap, place: .headInsertEventTap, options: .defaultTap,
  eventsOfInterest: CGEventMask(1 << CGEventType.keyDown.rawValue | 1 << CGEventType.keyUp.rawValue),
  callback: { _, _, event, hold in usleep(UInt32(UInt(bitPattern: hold!))); return Unmanaged.passUnretained(event) },
  userInfo: UnsafeMutableRawPointer(bitPattern: hold))
guard let tap else { print("no permission"); exit(1) }
CFRunLoopAddSource(CFRunLoopGetCurrent(), CFMachPortCreateRunLoopSource(nil, tap, 0), .commonModes)
print("on")
fflush(stdout)
CFRunLoopRun()
