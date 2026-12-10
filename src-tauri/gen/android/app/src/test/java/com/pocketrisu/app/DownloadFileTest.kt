package com.pocketrisu.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class DownloadFileTest {
  @get:Rule val folder = TemporaryFolder()

  @Test fun reservesUniqueNamesWithoutOverwritingExistingFiles() {
    val original = folder.newFile("export.risup")
    original.writeText("existing")
    val first = uniqueDownloadFile(folder.root, original.name)
    val second = uniqueDownloadFile(folder.root, original.name)
    assertEquals("export (1).risup", first.name)
    assertEquals("export (2).risup", second.name)
    assertTrue(first.exists() && second.exists())
    assertEquals("existing", original.readText())
  }
}
