<button id="demo">Click me</button>

<script>
document.getElementById("demo").addEventListener("click", function () {
  this.textContent = "clicked";
});
</script>
