# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

import unittest

from prepare import GRADLE_SHA256, application_build, gradle_properties, wrapper_properties


TEMPLATE = """plugins { id("com.android.application") }
android {
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_1_8
        targetCompatibility = JavaVersion.VERSION_1_8
    }
}
kotlin { compilerOptions { jvmTarget = JvmTarget.JVM_1_8 } }
"""


class PrepareTest(unittest.TestCase):
    def test_wrapper_pins_fresh_projects_and_checks_reused_ones(self):
        fresh = "distributionUrl=https://services.gradle.org/distributions/gradle-9.6.1-bin.zip\n"
        pin = f"distributionSha256Sum={GRADLE_SHA256}\n"
        self.assertEqual(wrapper_properties(fresh), fresh + pin)
        self.assertEqual(wrapper_properties(fresh + pin), fresh + pin)
        self.assertEqual(wrapper_properties(fresh + "#" + pin), fresh + "#" + pin + pin)
        for bad in (fresh + pin + pin, fresh + "distributionSha256Sum=stale", "#" + fresh):
            with self.assertRaises(RuntimeError):
                wrapper_properties(bad)

    def test_repeated_preparation_keeps_java_and_kotlin_aligned(self):
        build = application_build(TEMPLATE, "1.0", "verifier.aar")
        self.assertEqual(application_build(build, "1.0", "verifier.aar"), build)
        self.assertIn("sourceCompatibility = JavaVersion.VERSION_17", build)
        self.assertIn("targetCompatibility = JavaVersion.VERSION_17", build)
        self.assertIn("jvmTarget = JvmTarget.JVM_17", build)
        self.assertIn("allWarningsAsErrors.set(true)", build)
        self.assertNotIn("\nandroid {", build)

    def test_unrecognized_compiler_target_requires_review(self):
        changed = TEMPLATE.replace("JVM_1_8", "JVM_21")
        with self.assertRaises(ValueError):
            application_build(changed, "1.0", "verifier.aar")

    def test_missing_rules_are_fatal_without_changing_kotlin_plugin_selection(self):
        required = "android.builtInKotlin=false\nandroid.newDsl=false\n"
        generated = "android.proguard.failOnMissingFiles=false\n" + required
        self.assertEqual(gradle_properties(generated), required)
        self.assertEqual(gradle_properties(required), required)
