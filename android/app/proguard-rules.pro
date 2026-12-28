# Keep kotlinx.serialization generated serializers and companions.
-keepattributes *Annotation*, InnerClasses, Signature
-dontnote kotlinx.serialization.AnnotationsKt

-keepclassmembers class kotlinx.serialization.json.** {
    *** Companion;
}
-keepclasseswithmembers class kotlinx.serialization.json.** {
    kotlinx.serialization.KSerializer serializer(...);
}
-keep,includedescriptorclasses class io.github.nathanielinman.switchyard.**$$serializer { *; }
-keepclassmembers class io.github.nathanielinman.switchyard.** {
    *** Companion;
}
-keepclasseswithmembers class io.github.nathanielinman.switchyard.** {
    kotlinx.serialization.KSerializer serializer(...);
}
# Android manifest components.
-keep class io.github.nathanielinman.switchyard.SwitchyardApp
-keep class io.github.nathanielinman.switchyard.MainActivity
-keep class io.github.nathanielinman.switchyard.RunWatchService
-keep class io.github.nathanielinman.switchyard.WatchActionReceiver
-keep class io.github.nathanielinman.switchyard.WidgetProvider
-keep class io.github.nathanielinman.switchyard.LampTile
-keep class io.github.nathanielinman.switchyard.Watch { public <init>(...); }
